//! credential_vault：平台无关的整文件 AEAD 加密凭据保险库编解码器与 `VaultStore<K: KekProvider>`。
//!
//! 线格式 v1（零明文账号 ID / revision，文件上限 4 MiB）：
//! ```text
//! magic(8 = b"FPVAULT1")
//! || version(u16 BE = 1)
//! || suite(u16 BE = 1)
//! || kek_id(16B)           // 固定偏移 12..28
//! || seq(u64 BE)
//! || salt(32B CSPRNG)      // 每次写入（含重试）均独立生成
//! || ct_len(u32 BE)
//! || ciphertext            // AES-256-GCM 密文（与明文等长）
//! || tag(16B)              // AES-256-GCM 认证标签
//! ```
//!
//! 密钥派生与加密（零新增依赖，复用 `ring` + `getrandom` + `zeroize` + `subtle`）：
//! - `file_key = HKDF-SHA256(salt, ikm = KEK(32B), info = b"featherpost.vault.file-key.v1" || kek_id(16B))`
//! - `AES-256-GCM`，`nonce = [0u8; 12]`（每次写入独立随机 `salt` 派生一次性密钥），
//!   `AAD = magic..ct_len`（密文之前全部 72 字节完整头部）。
//! - 明文体为紧凑二进制记录流（绝不经过 serde JSON 字符串，全程使用预分配 `Zeroizing<Vec<u8>>`）：
//!   `count(u32 BE)` + 严格按 `attr` 升序唯一排列的记录：
//!   `{ attr_len(u16 BE), attr(UTF-8), flags(u8), legacy_mdat(i64 BE), migrated_launch(16B), secret_len(u32 BE), secret(bytes) }`。

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::account_catalog::{CredentialKey, MAX_OAUTH_SECRET_BYTES};
use crate::atomic_file::{
    check_private_dir, publish_atomically, read_private_file_in_private_dir, rename_private_file,
    AtomicFileError,
};
use crate::credential::{
    check_secret_budget, CredentialAttrListing, CredentialError, CredentialErrorKind,
    CredentialPresence, CredentialStore, SecretBuffer,
};
use crate::credential_kek::{KekCopyMeta, KekId, KekProvider, KEK_ID_LEN, KEK_LEN};

/// 保险库魔数（8 字节）。
pub const VAULT_MAGIC: &[u8; 8] = b"FPVAULT1";
/// 当前支持的线格式版本。
pub const VAULT_VERSION_V1: u16 = 1;
/// 密码学套件编号 1：HKDF-SHA256 + AES-256-GCM。
pub const VAULT_SUITE_V1: u16 = 1;
/// HKDF info 固定域分隔前缀。
pub const VAULT_HKDF_INFO_PREFIX: &[u8] = b"featherpost.vault.file-key.v1";
/// 固定头部长度：`8 + 2 + 2 + 16 + 8 + 32 + 4 = 72` 字节。
pub const VAULT_HEADER_LEN: usize = 72;
/// 头部内 `kek_id` 固定偏移范围。
pub const VAULT_HEADER_KEK_ID_RANGE: std::ops::Range<usize> = 12..28;
/// 每次写入生成的随机 HKDF salt 字节长度。
pub const VAULT_SALT_LEN: usize = 32;
/// AES-256-GCM 认证标签字节长度。
pub const VAULT_TAG_LEN: usize = 16;
/// AES-256-GCM 固定全零 nonce（由每次写入独立随机 32B salt 派生唯一密钥保证安全性）。
const VAULT_ZERO_NONCE: [u8; 12] = [0u8; 12];
/// 最小合法明文长度：仅 `count(u32 BE) = 0`。
const MIN_PLAINTEXT_LEN: usize = 4;
/// 保险库文件总大小硬上限（4 MiB）。
pub const MAX_VAULT_FILE_BYTES: usize = 4 * 1024 * 1024;
/// 保险库最大记录条数硬上限（64 账户 × 3 角色 + 暂存余量）。
pub const MAX_VAULT_RECORDS: usize = 384;
/// 记录标志位：该记录由旧逐账号 Keychain 迁移而来（供后续阶段安全清理判断）。
pub const RECORD_FLAG_MIGRATED_FROM_LEGACY: u8 = 0x01;
/// 归档孤立保险库时的同目录后缀（仅保留 1 份）。
pub const ORPHANED_VAULT_SUFFIX: &str = ".orphaned";

// —— 编解码数据结构与错误 ——

/// 已解析的固定 72 字节保险库头部（不含任何账号明文索引）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaultHeader {
    pub version: u16,
    pub suite: u16,
    pub kek_id: KekId,
    pub seq: u64,
    pub salt: [u8; VAULT_SALT_LEN],
    pub ct_len: u32,
}

/// 保险库内单条加密凭据记录；`Debug` 永不回显秘密字节，离开作用域自动清零。
#[derive(Clone, PartialEq, Eq)]
pub struct VaultRecord {
    pub attr: String,
    pub flags: u8,
    pub legacy_mdat: i64,
    pub migrated_launch: [u8; 16],
    pub secret: Zeroizing<Vec<u8>>,
}

impl VaultRecord {
    pub fn new(
        attr: impl Into<String>,
        flags: u8,
        legacy_mdat: i64,
        migrated_launch: [u8; 16],
        secret: Vec<u8>,
    ) -> Self {
        Self {
            attr: attr.into(),
            flags,
            legacy_mdat,
            migrated_launch,
            secret: Zeroizing::new(secret),
        }
    }
}

impl fmt::Debug for VaultRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultRecord")
            .field("attr", &self.attr)
            .field("flags", &self.flags)
            .field("legacy_mdat", &self.legacy_mdat)
            .field("secret_len", &self.secret.len())
            .finish()
    }
}

/// 已通过 AEAD 认证并解析校验的完整保险库快照。
#[derive(Clone, PartialEq, Eq)]
pub struct VaultSnapshot {
    pub kek_id: KekId,
    pub seq: u64,
    pub records: Vec<VaultRecord>,
}

impl VaultSnapshot {
    pub fn key_set(&self) -> HashSet<String> {
        self.records.iter().map(|r| r.attr.clone()).collect()
    }
}

impl fmt::Debug for VaultSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSnapshot")
            .field("kek_id", &self.kek_id)
            .field("seq", &self.seq)
            .field("record_count", &self.records.len())
            .finish()
    }
}

/// 纯编解码层错误分类（绝不泄露任何明文秘密）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultCodecError {
    FileTooLarge { size: usize, limit: usize },
    Truncated,
    TrailingBytes,
    InvalidMagic,
    UnsupportedVersion(u16),
    UnsupportedSuite(u16),
    AuthenticationFailed,
    TooManyRecords { count: usize, limit: usize },
    InvalidAttr(&'static str),
    UnsortedOrDuplicateAttr,
    SecretTooLarge { len: usize, limit: usize },
    MalformedPlaintext(&'static str),
    RngUnavailable,
    CryptoFailure,
    SequenceOverflow,
}

impl fmt::Display for VaultCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileTooLarge { size, limit } => {
                write!(f, "凭据保险库体积 {size} 字节超过上限 {limit} 字节")
            }
            Self::Truncated => f.write_str("凭据保险库数据截断或不完整"),
            Self::TrailingBytes => f.write_str("凭据保险库包含未认证的尾部冗余字节"),
            Self::InvalidMagic => f.write_str("凭据保险库魔数无效"),
            Self::UnsupportedVersion(v) => {
                write!(f, "凭据保险库格式版本 {v} 不受当前程序支持（fail-closed）")
            }
            Self::UnsupportedSuite(s) => {
                write!(f, "凭据保险库密码学套件 {s} 不受当前程序支持（fail-closed）")
            }
            Self::AuthenticationFailed => f.write_str("凭据保险库 AEAD 认证失败（密钥不匹配或文件被篡改）"),
            Self::TooManyRecords { count, limit } => {
                write!(f, "凭据保险库记录数 {count} 超过上限 {limit}")
            }
            Self::InvalidAttr(reason) => write!(f, "凭据保险库记录键无效: {reason}"),
            Self::UnsortedOrDuplicateAttr => {
                f.write_str("凭据保险库记录未按唯一严格升序排列")
            }
            Self::SecretTooLarge { len, limit } => {
                write!(f, "凭据记录秘密长度 {len} 超过上限 {limit} 字节")
            }
            Self::MalformedPlaintext(reason) => write!(f, "凭据保险库明文结构损坏: {reason}"),
            Self::RngUnavailable => f.write_str("系统随机源不可用，无法派生写入盐值"),
            Self::CryptoFailure => f.write_str("凭据保险库加解密原语执行失败"),
            Self::SequenceOverflow => f.write_str("凭据保险库序列号溢出"),
        }
    }
}

impl std::error::Error for VaultCodecError {}

impl From<VaultCodecError> for CredentialError {
    fn from(error: VaultCodecError) -> Self {
        let kind = match error {
            VaultCodecError::SecretTooLarge { .. }
            | VaultCodecError::TooManyRecords { .. }
            | VaultCodecError::InvalidAttr(_) => CredentialErrorKind::InvalidInput,
            VaultCodecError::RngUnavailable => CredentialErrorKind::Unavailable,
            _ => CredentialErrorKind::Os,
        };
        CredentialError::new(kind, None, error.to_string())
    }
}

// —— HKDF + AES-256-GCM 编解码核心 ——

struct Aes256KeyType;

impl KeyType for Aes256KeyType {
    fn len(&self) -> usize {
        32
    }
}

fn derive_file_key(
    kek: &[u8; KEK_LEN],
    kek_id: &KekId,
    salt: &[u8; VAULT_SALT_LEN],
) -> Result<LessSafeKey, VaultCodecError> {
    let hkdf_salt = Salt::new(HKDF_SHA256, salt);
    let prk = hkdf_salt.extract(kek);
    let info = [VAULT_HKDF_INFO_PREFIX, kek_id.as_bytes().as_slice()];
    let okm = prk
        .expand(&info, Aes256KeyType)
        .map_err(|_| VaultCodecError::CryptoFailure)?;
    let mut raw_key = Zeroizing::new([0u8; 32]);
    okm.fill(&mut *raw_key)
        .map_err(|_| VaultCodecError::CryptoFailure)?;
    let unbound = UnboundKey::new(&AES_256_GCM, &*raw_key)
        .map_err(|_| VaultCodecError::CryptoFailure)?;
    Ok(LessSafeKey::new(unbound))
}

/// 仅解析并校验固定 72 字节头部与整体长度边界（不解密、不触碰 KEK）。
pub fn parse_vault_header(bytes: &[u8]) -> Result<VaultHeader, VaultCodecError> {
    if bytes.len() > MAX_VAULT_FILE_BYTES {
        return Err(VaultCodecError::FileTooLarge {
            size: bytes.len(),
            limit: MAX_VAULT_FILE_BYTES,
        });
    }
    if bytes.len() < VAULT_HEADER_LEN + MIN_PLAINTEXT_LEN + VAULT_TAG_LEN {
        return Err(VaultCodecError::Truncated);
    }
    if &bytes[0..8] != VAULT_MAGIC {
        return Err(VaultCodecError::InvalidMagic);
    }
    let version = u16::from_be_bytes([bytes[8], bytes[9]]);
    if version != VAULT_VERSION_V1 {
        return Err(VaultCodecError::UnsupportedVersion(version));
    }
    let suite = u16::from_be_bytes([bytes[10], bytes[11]]);
    if suite != VAULT_SUITE_V1 {
        return Err(VaultCodecError::UnsupportedSuite(suite));
    }
    let mut kek_id_bytes = [0u8; KEK_ID_LEN];
    kek_id_bytes.copy_from_slice(&bytes[VAULT_HEADER_KEK_ID_RANGE]);
    let seq = u64::from_be_bytes(bytes[28..36].try_into().unwrap());
    let mut salt = [0u8; VAULT_SALT_LEN];
    salt.copy_from_slice(&bytes[36..68]);
    let ct_len = u32::from_be_bytes(bytes[68..72].try_into().unwrap());
    let ct_len_usize = usize::try_from(ct_len).map_err(|_| VaultCodecError::Truncated)?;
    if ct_len_usize < MIN_PLAINTEXT_LEN {
        return Err(VaultCodecError::MalformedPlaintext("密文长度小于最小记录头"));
    }
    let expected_total = VAULT_HEADER_LEN
        .checked_add(ct_len_usize)
        .and_then(|n| n.checked_add(VAULT_TAG_LEN))
        .ok_or(VaultCodecError::FileTooLarge {
            size: usize::MAX,
            limit: MAX_VAULT_FILE_BYTES,
        })?;
    if expected_total > MAX_VAULT_FILE_BYTES {
        return Err(VaultCodecError::FileTooLarge {
            size: expected_total,
            limit: MAX_VAULT_FILE_BYTES,
        });
    }
    match bytes.len().cmp(&expected_total) {
        std::cmp::Ordering::Less => return Err(VaultCodecError::Truncated),
        std::cmp::Ordering::Greater => return Err(VaultCodecError::TrailingBytes),
        std::cmp::Ordering::Equal => {}
    }

    Ok(VaultHeader {
        version,
        suite,
        kek_id: KekId::from_bytes(kek_id_bytes),
        seq,
        salt,
        ct_len,
    })
}

fn encode_records_into_zeroizing(
    records: &[VaultRecord],
) -> Result<Zeroizing<Vec<u8>>, VaultCodecError> {
    if records.len() > MAX_VAULT_RECORDS {
        return Err(VaultCodecError::TooManyRecords {
            count: records.len(),
            limit: MAX_VAULT_RECORDS,
        });
    }

    // 校验唯一严格升序并预先计算精确字节容量，避免明文缓冲扩容产生未清零旧堆副本。
    let mut total_len: usize = 4; // count: u32 BE
    let mut prev_attr: Option<&str> = None;
    for record in records {
        if record.attr.is_empty() {
            return Err(VaultCodecError::InvalidAttr("记录键不能为空"));
        }
        if record.attr.len() > u16::MAX as usize {
            return Err(VaultCodecError::InvalidAttr("记录键超过 u16 上限"));
        }
        if let Some(prev) = prev_attr {
            if prev >= record.attr.as_str() {
                return Err(VaultCodecError::UnsortedOrDuplicateAttr);
            }
        }
        prev_attr = Some(record.attr.as_str());

        if record.secret.len() > MAX_OAUTH_SECRET_BYTES {
            return Err(VaultCodecError::SecretTooLarge {
                len: record.secret.len(),
                limit: MAX_OAUTH_SECRET_BYTES,
            });
        }
        // attr_len(2) + attr + flags(1) + legacy_mdat(8) + migrated_launch(16) + secret_len(4) + secret
        let entry_len = 2usize
            .checked_add(record.attr.len())
            .and_then(|n| n.checked_add(1 + 8 + 16 + 4))
            .and_then(|n| n.checked_add(record.secret.len()))
            .ok_or(VaultCodecError::FileTooLarge {
                size: usize::MAX,
                limit: MAX_VAULT_FILE_BYTES,
            })?;
        total_len = total_len
            .checked_add(entry_len)
            .ok_or(VaultCodecError::FileTooLarge {
                size: usize::MAX,
                limit: MAX_VAULT_FILE_BYTES,
            })?;
    }

    let total_file_size = VAULT_HEADER_LEN
        .checked_add(total_len)
        .and_then(|n| n.checked_add(VAULT_TAG_LEN))
        .ok_or(VaultCodecError::FileTooLarge {
            size: usize::MAX,
            limit: MAX_VAULT_FILE_BYTES,
        })?;
    if total_file_size > MAX_VAULT_FILE_BYTES {
        return Err(VaultCodecError::FileTooLarge {
            size: total_file_size,
            limit: MAX_VAULT_FILE_BYTES,
        });
    }

    let mut plain = Zeroizing::new(Vec::with_capacity(total_len));
    plain.extend_from_slice(&(records.len() as u32).to_be_bytes());
    for record in records {
        plain.extend_from_slice(&(record.attr.len() as u16).to_be_bytes());
        plain.extend_from_slice(record.attr.as_bytes());
        plain.push(record.flags);
        plain.extend_from_slice(&record.legacy_mdat.to_be_bytes());
        plain.extend_from_slice(&record.migrated_launch);
        plain.extend_from_slice(&(record.secret.len() as u32).to_be_bytes());
        plain.extend_from_slice(&record.secret);
    }
    debug_assert_eq!(plain.len(), total_len);
    Ok(plain)
}

fn decode_records(plain: &[u8]) -> Result<Vec<VaultRecord>, VaultCodecError> {
    if plain.len() < MIN_PLAINTEXT_LEN {
        return Err(VaultCodecError::MalformedPlaintext("缺少记录计数"));
    }
    let count = u32::from_be_bytes(plain[0..4].try_into().unwrap()) as usize;
    if count > MAX_VAULT_RECORDS {
        return Err(VaultCodecError::TooManyRecords {
            count,
            limit: MAX_VAULT_RECORDS,
        });
    }
    let mut cursor = 4usize;
    let mut records = Vec::with_capacity(count);
    let mut prev_attr: Option<String> = None;

    for _ in 0..count {
        if plain.len().saturating_sub(cursor) < 2 {
            return Err(VaultCodecError::MalformedPlaintext("记录键长度截断"));
        }
        let attr_len = u16::from_be_bytes([plain[cursor], plain[cursor + 1]]) as usize;
        cursor += 2;
        if attr_len == 0 {
            return Err(VaultCodecError::InvalidAttr("记录键不能为空"));
        }
        if plain.len().saturating_sub(cursor) < attr_len {
            return Err(VaultCodecError::MalformedPlaintext("记录键字节截断"));
        }
        let attr = std::str::from_utf8(&plain[cursor..cursor + attr_len])
            .map_err(|_| VaultCodecError::InvalidAttr("记录键不是有效 UTF-8"))?
            .to_string();
        cursor += attr_len;

        if let Some(prev) = prev_attr.as_deref() {
            if prev >= attr.as_str() {
                return Err(VaultCodecError::UnsortedOrDuplicateAttr);
            }
        }
        prev_attr = Some(attr.clone());

        // flags(1) + legacy_mdat(8) + migrated_launch(16) + secret_len(4) = 29 bytes
        if plain.len().saturating_sub(cursor) < 29 {
            return Err(VaultCodecError::MalformedPlaintext("记录元数据截断"));
        }
        let flags = plain[cursor];
        cursor += 1;
        let legacy_mdat = i64::from_be_bytes(plain[cursor..cursor + 8].try_into().unwrap());
        cursor += 8;
        let mut migrated_launch = [0u8; 16];
        migrated_launch.copy_from_slice(&plain[cursor..cursor + 16]);
        cursor += 16;
        let secret_len = u32::from_be_bytes(plain[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;

        if secret_len > MAX_OAUTH_SECRET_BYTES {
            return Err(VaultCodecError::SecretTooLarge {
                len: secret_len,
                limit: MAX_OAUTH_SECRET_BYTES,
            });
        }
        if plain.len().saturating_sub(cursor) < secret_len {
            return Err(VaultCodecError::MalformedPlaintext("秘密字节截断"));
        }
        let mut secret = Zeroizing::new(Vec::with_capacity(secret_len));
        secret.extend_from_slice(&plain[cursor..cursor + secret_len]);
        cursor += secret_len;

        records.push(VaultRecord {
            attr,
            flags,
            legacy_mdat,
            migrated_launch,
            secret,
        });
    }

    if cursor != plain.len() {
        return Err(VaultCodecError::TrailingBytes);
    }
    Ok(records)
}

/// 每次调用均从系统 CSPRNG 生成全新 32 字节 salt 并封包加密保险库。
///
/// 要求 `records` 已按 `attr` 严格唯一升序排列。
pub fn seal_vault(
    kek: &[u8; KEK_LEN],
    kek_id: KekId,
    seq: u64,
    records: &[VaultRecord],
) -> Result<Vec<u8>, VaultCodecError> {
    let mut salt = [0u8; VAULT_SALT_LEN];
    getrandom::fill(&mut salt).map_err(|_| VaultCodecError::RngUnavailable)?;
    seal_vault_with_salt(kek, kek_id, seq, &salt, records)
}

/// 使用显式 32 字节 salt 封包加密保险库（供确定性测试向量使用；生产写入一律走 [`seal_vault`]）。
pub fn seal_vault_with_salt(
    kek: &[u8; KEK_LEN],
    kek_id: KekId,
    seq: u64,
    salt: &[u8; VAULT_SALT_LEN],
    records: &[VaultRecord],
) -> Result<Vec<u8>, VaultCodecError> {
    let mut buf = encode_records_into_zeroizing(records)?;
    let ct_len = u32::try_from(buf.len()).map_err(|_| VaultCodecError::FileTooLarge {
        size: buf.len(),
        limit: MAX_VAULT_FILE_BYTES,
    })?;

    let mut header = [0u8; VAULT_HEADER_LEN];
    header[0..8].copy_from_slice(VAULT_MAGIC);
    header[8..10].copy_from_slice(&VAULT_VERSION_V1.to_be_bytes());
    header[10..12].copy_from_slice(&VAULT_SUITE_V1.to_be_bytes());
    header[12..28].copy_from_slice(kek_id.as_bytes());
    header[28..36].copy_from_slice(&seq.to_be_bytes());
    header[36..68].copy_from_slice(salt);
    header[68..72].copy_from_slice(&ct_len.to_be_bytes());

    let file_key = derive_file_key(kek, &kek_id, salt)?;
    let tag = file_key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(VAULT_ZERO_NONCE),
            Aad::from(&header),
            &mut buf,
        )
        .map_err(|_| VaultCodecError::CryptoFailure)?;

    let total_size = VAULT_HEADER_LEN + buf.len() + VAULT_TAG_LEN;
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(&header);
    out.extend_from_slice(&buf);
    out.extend_from_slice(tag.as_ref());
    debug_assert_eq!(out.len(), total_size);
    Ok(out)
}

/// 校验头部与完整 AEAD 标签后再解析明文二进制记录流；任何字节篡改/截断/尾随/错密钥均 fail-closed。
pub fn open_vault(kek: &[u8; KEK_LEN], bytes: &[u8]) -> Result<VaultSnapshot, VaultCodecError> {
    let header = parse_vault_header(bytes)?;
    let aad = Aad::from(&bytes[..VAULT_HEADER_LEN]);
    let file_key = derive_file_key(kek, &header.kek_id, &header.salt)?;

    let ct_and_tag_len = bytes.len() - VAULT_HEADER_LEN;
    let mut work = Zeroizing::new(Vec::with_capacity(ct_and_tag_len));
    work.extend_from_slice(&bytes[VAULT_HEADER_LEN..]);

    let plaintext = file_key
        .open_in_place(
            Nonce::assume_unique_for_key(VAULT_ZERO_NONCE),
            aad,
            &mut work,
        )
        .map_err(|_| VaultCodecError::AuthenticationFailed)?;

    let records = decode_records(plaintext)?;
    Ok(VaultSnapshot {
        kek_id: header.kek_id,
        seq: header.seq,
        records,
    })
}

// —— VaultStore<K: KekProvider> ——

/// 零明文存在性查询三态（与 [`CredentialPresence`] 同一定义，保持向后兼容）。
pub type VaultPresence = CredentialPresence;

struct UnlockedVault {
    kek_id: KekId,
    kek: Zeroizing<[u8; KEK_LEN]>,
    snapshot: VaultSnapshot,
    session_epoch: u64,
}

struct UnlockedSession {
    kek_id: KekId,
    kek: Zeroizing<[u8; KEK_LEN]>,
    seq: u64,
    authenticated_keys: HashSet<String>,
}

struct VaultState {
    session: Option<UnlockedSession>,
    /// 进程级粘性 KEK 失败（仅 UserCanceled / AuthDenied），跨全部账号生效，直至显式 `user_retry()`。
    sticky_failure: Option<(CredentialErrorKind, Option<i32>)>,
    /// 延迟孤儿裁剪队列：在下一次已认证打开/写入时执行；`save(key)` 会立即移除该键。
    pending_orphan_prune: HashSet<String>,
    /// 并发防竞态纪元：每次 `lock_session()` 递增，防止在途解锁回写已锁定会话。
    session_epoch: u64,
    /// 并发防竞态纪元：每次 `user_retry()` 递增，防止旧失败覆盖用户重试后的状态。
    retry_epoch: u64,
}

/// 平台无关的加密凭据保险库存储实现（由 `MigratingStore` 在 macOS 受管目录生产路径下驱动）。
pub struct VaultStore<K: KekProvider> {
    vault_path: PathBuf,
    kek_provider: K,
    launch_id: [u8; 16],
    /// 串行化全部涉及文件/KEK 秘密读写的事务；元数据 `presence` / `list_attrs` 绝不等待此锁。
    op_lock: Mutex<()>,
    /// 轻量内存状态锁：绝不在持有此锁期间执行磁盘 IO 或 Keychain FFI。
    state: Mutex<VaultState>,
}

impl<K: KekProvider> VaultStore<K> {
    pub fn new(vault_path: PathBuf, kek_provider: K) -> Self {
        let mut launch_id = [0u8; 16];
        // launch_id 仅用于区分同进程与跨进程启动；若罕见 RNG 不可用也不在构造期 panic。
        let _ = getrandom::fill(&mut launch_id);
        Self {
            vault_path,
            kek_provider,
            launch_id,
            op_lock: Mutex::new(()),
            state: Mutex::new(VaultState {
                session: None,
                sticky_failure: None,
                pending_orphan_prune: HashSet::new(),
                session_epoch: 0,
                retry_epoch: 0,
            }),
        }
    }

    pub fn vault_path(&self) -> &Path {
        &self.vault_path
    }

    pub fn kek_provider(&self) -> &K {
        &self.kek_provider
    }

    pub fn launch_id(&self) -> [u8; 16] {
        self.launch_id
    }

    /// 由 `vault_path` 派生的同目录孤立归档路径（`credentials.vault.orphaned`，最多保留 1 份）。
    pub fn orphaned_vault_path(vault_path: &Path) -> PathBuf {
        let mut os = OsString::from(vault_path.as_os_str());
        os.push(ORPHANED_VAULT_SUFFIX);
        PathBuf::from(os)
    }

    pub fn is_unlocked(&self) -> bool {
        self.lock_state().session.is_some()
    }

    pub fn last_authenticated_seq(&self) -> Option<u64> {
        self.lock_state().session.as_ref().map(|s| s.seq)
    }

    pub fn has_sticky_failure(&self) -> bool {
        self.lock_state().sticky_failure.is_some()
    }

    /// 若当前会话已认证解锁，返回内存已认证键集合的副本（绝不阻塞在 `op_lock` 上，绝不触碰磁盘或 Keychain）。
    pub(crate) fn authenticated_keys(&self) -> Option<HashSet<String>> {
        self.lock_state()
            .session
            .as_ref()
            .map(|s| s.authenticated_keys.clone())
    }

    /// 仅当保险库已在本次会话认证解锁时，以内存缓存 KEK 打开最新镜像并执行批量变更回调：
    /// - 未解锁、锁存失败或文件缺失时直接返回 `Ok(false)`（绝不解锁 KEK 或弹窗）；
    /// - 回调返回 `false` 时跳过磁盘写入；返回 `true` 时在单次原子写盘中落定全部变更。
    pub(crate) fn with_authenticated_snapshot_mut<F>(&self, f: F) -> Result<bool, CredentialError>
    where
        F: FnOnce(&mut Vec<VaultRecord>) -> bool,
    {
        let _op = self.lock_op();
        let (cached_kek_id, cached_kek, session_epoch) = {
            let state = self.lock_state();
            if state.sticky_failure.is_some() {
                return Ok(false);
            }
            let Some(session) = state.session.as_ref() else {
                return Ok(false);
            };
            (session.kek_id, session.kek.clone(), state.session_epoch)
        };

        let Some(bytes) = self.read_vault_bytes()? else {
            return Ok(false);
        };
        let header = parse_vault_header(&bytes).map_err(CredentialError::from)?;
        if header.kek_id != cached_kek_id {
            return Ok(false);
        }

        let mut snapshot = open_vault(&cached_kek, &bytes).map_err(CredentialError::from)?;
        if !f(&mut snapshot.records) {
            return Ok(false);
        }
        let pruned = self.take_applicable_prunes(&mut snapshot.records, None);
        let next_seq = snapshot
            .seq
            .checked_add(1)
            .ok_or(VaultCodecError::SequenceOverflow)?;
        self.publish_snapshot(
            cached_kek_id,
            &cached_kek,
            next_seq,
            &snapshot.records,
            session_epoch,
            &pruned,
        )?;
        Ok(true)
    }

    /// 清除进程级粘性 KEK 拒绝/取消态（仅由显式用户操作触发）。
    pub fn user_retry(&self) {
        let mut state = self.lock_state();
        state.sticky_failure = None;
        state.retry_epoch = state.retry_epoch.wrapping_add(1);
    }

    /// 锁定会话：立即清零内存 32B KEK 并清空已认证键集合（休眠/锁屏/停机时调用）。
    pub fn lock_session(&self) {
        let mut state = self.lock_state();
        state.session = None;
        state.session_epoch = state.session_epoch.wrapping_add(1);
    }

    /// 将孤儿键加入延迟裁剪集合（绝不触发 KEK 解锁或弹窗），于下次已认证打开/写入时生效。
    pub fn queue_orphan_prune<I>(&self, keys: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut state = self.lock_state();
        state.pending_orphan_prune.extend(keys);
    }

    /// 零明文存在性查询（绝不阻塞在秘密工作锁上，绝不触发 Keychain 弹窗）。
    pub fn presence(&self, key: &CredentialKey) -> Result<VaultPresence, CredentialError> {
        let attr = key.attr_account();
        {
            let state = self.lock_state();
            if let Some(session) = state.session.as_ref() {
                return Ok(if session.authenticated_keys.contains(&attr) {
                    VaultPresence::Saved
                } else {
                    VaultPresence::Missing
                });
            }
        }

        // 未解锁态：读取文件头（不解密）+ 无弹窗 list_copies。
        let Some(bytes) = self.read_vault_bytes()? else {
            return Ok(VaultPresence::Missing);
        };
        let header = parse_vault_header(&bytes).map_err(CredentialError::from)?;
        match self.kek_provider.list_copies(&header.kek_id) {
            Ok(copies) if copies.is_empty() => Ok(VaultPresence::Missing),
            Ok(_) => Ok(VaultPresence::Unknown),
            // 钥匙串暂时锁定/不可用时绝不可误判为 Missing，保守返回 Unknown。
            Err(error) if error.kind() == CredentialErrorKind::Unavailable => {
                Ok(VaultPresence::Unknown)
            }
            Err(error) => Err(error),
        }
    }

    /// 读取包含迁移元数据的完整记录（供后续 PR 2/3 迁移与第 2 次启动校验清理使用）。
    pub fn load_record(&self, key: &CredentialKey) -> Result<VaultRecord, CredentialError> {
        let _op = self.lock_op();
        let Some(bytes) = self.read_vault_bytes()? else {
            self.clear_session_if_present();
            return Err(CredentialError::not_found(None, "凭据保险库中不存在该条目"));
        };
        let mut unlocked = self.unlock_and_open(&bytes)?;
        self.apply_pending_prunes_on_read(
            unlocked.kek_id,
            &unlocked.kek,
            &mut unlocked.snapshot,
            unlocked.session_epoch,
        );

        let attr = key.attr_account();
        unlocked
            .snapshot
            .records
            .into_iter()
            .find(|r| r.attr == attr)
            .ok_or_else(|| CredentialError::not_found(None, "凭据保险库中不存在该条目"))
    }

    /// 保存带自定义迁移元数据的记录（`save` 的底层统一实现）。
    pub fn save_record(
        &self,
        key: &CredentialKey,
        secret: &[u8],
        flags: u8,
        legacy_mdat: i64,
        migrated_launch: [u8; 16],
    ) -> Result<(), CredentialError> {
        check_secret_budget(key, secret, true)?;
        let attr = key.attr_account();
        let _op = self.lock_op();

        // 任何保存必须立刻将该键移出延迟孤儿裁剪列表（防止崩溃遗留同 revision 被误删）。
        let (session_epoch, retry_epoch) = {
            let mut state = self.lock_state();
            state.pending_orphan_prune.remove(&attr);
            if let Some((kind, status)) = state.sticky_failure {
                return Err(sticky_error(kind, status));
            }
            (state.session_epoch, state.retry_epoch)
        };

        let existing_bytes = self.read_vault_bytes()?;
        match existing_bytes {
            None => {
                self.clear_session_if_present();
                let record = VaultRecord::new(
                    attr,
                    flags,
                    legacy_mdat,
                    migrated_launch,
                    secret.to_vec(),
                );
                self.init_new_vault(record, session_epoch, retry_epoch)
            }
            Some(bytes) => {
                let header = parse_vault_header(&bytes).map_err(CredentialError::from)?;
                // 检查是否已解锁同 kek_id，避免在钥匙串中途锁定时影响常规写入。
                let cached = self.cached_kek_for(&header.kek_id);
                if cached.is_none() {
                    let copies = self.kek_provider.list_copies(&header.kek_id)?;
                    if copies.is_empty() {
                        // 经无弹窗查询确认为孤立保险库（0 副本）：
                        // 仅在显式 save 时归档旧文件为 credentials.vault.orphaned（保留 1 份），
                        // 再初始化全新的 KEK + 保险库。
                        let orphaned = Self::orphaned_vault_path(&self.vault_path);
                        rename_private_file(&self.vault_path, &orphaned)
                            .map_err(map_atomic_error)?;
                        self.clear_session_if_present();
                        let record = VaultRecord::new(
                            attr,
                            flags,
                            legacy_mdat,
                            migrated_launch,
                            secret.to_vec(),
                        );
                        return self.init_new_vault(record, session_epoch, retry_epoch);
                    }
                }

                let mut unlocked = self.unlock_and_open(&bytes)?;
                let pruned = self.take_applicable_prunes(&mut unlocked.snapshot.records, Some(&attr));
                upsert_record(
                    &mut unlocked.snapshot.records,
                    VaultRecord::new(attr, flags, legacy_mdat, migrated_launch, secret.to_vec()),
                );
                let next_seq = unlocked
                    .snapshot
                    .seq
                    .checked_add(1)
                    .ok_or(VaultCodecError::SequenceOverflow)?;
                self.publish_snapshot(
                    unlocked.kek_id,
                    &unlocked.kek,
                    next_seq,
                    &unlocked.snapshot.records,
                    unlocked.session_epoch,
                    &pruned,
                )
            }
        }
    }

    fn lock_op(&self) -> std::sync::MutexGuard<'_, ()> {
        self.op_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, VaultState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clear_session_if_present(&self) {
        let mut state = self.lock_state();
        state.session = None;
    }

    fn cached_kek_for(&self, kek_id: &KekId) -> Option<(Zeroizing<[u8; KEK_LEN]>, u64)> {
        let state = self.lock_state();
        state
            .session
            .as_ref()
            .filter(|s| s.kek_id == *kek_id)
            .map(|s| (s.kek.clone(), state.session_epoch))
    }

    fn read_vault_bytes(&self) -> Result<Option<Vec<u8>>, CredentialError> {
        read_private_file_in_private_dir(&self.vault_path, MAX_VAULT_FILE_BYTES as u64)
            .map_err(map_atomic_error)
    }

    fn latch_if_user_action(&self, error: &CredentialError, retry_epoch: u64) {
        if error.requires_user_action() {
            let mut state = self.lock_state();
            if state.retry_epoch == retry_epoch {
                state.sticky_failure = Some((error.kind(), error.status));
            }
        }
    }

    fn store_session_if_epoch_matches(
        &self,
        expected_epoch: u64,
        kek_id: KekId,
        kek: Zeroizing<[u8; KEK_LEN]>,
        seq: u64,
        keys: HashSet<String>,
    ) {
        let mut state = self.lock_state();
        if state.session_epoch == expected_epoch {
            state.session = Some(UnlockedSession {
                kek_id,
                kek,
                seq,
                authenticated_keys: keys,
            });
        }
    }

    fn init_new_vault(
        &self,
        initial_record: VaultRecord,
        session_epoch: u64,
        retry_epoch: u64,
    ) -> Result<(), CredentialError> {
        // 先校验父目录私密性（0700 且存在），避免在不可写目录下提前留下孤儿 KEK。
        let parent = self
            .vault_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| CredentialError::invalid("凭据保险库路径缺少父目录"))?;
        check_private_dir(parent).map_err(map_atomic_error)?;

        let kek_id = KekId::generate()?;
        let mut kek = Zeroizing::new([0u8; KEK_LEN]);
        getrandom::fill(&mut *kek)
            .map_err(|_| CredentialError::from(VaultCodecError::RngUnavailable))?;
        let owner_tag = self.kek_provider.current_owner_tag()?;

        // 严格顺序：1) add_copy → 2) read_copy 读回校验 → 3) 原子发布 credentials.vault。
        if let Err(error) = self.kek_provider.add_copy(&kek_id, &owner_tag, &kek) {
            self.latch_if_user_action(&error, retry_epoch);
            return Err(error);
        }
        let readback = match self.kek_provider.read_copy(&kek_id, &owner_tag) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.latch_if_user_action(&error, retry_epoch);
                return Err(error);
            }
        };
        if !bool::from(readback.as_slice().ct_eq(kek.as_slice())) {
            return Err(CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "新建 KEK 副本读回校验不一致",
            ));
        }

        let records = vec![initial_record];
        self.publish_snapshot(kek_id, &kek, 1, &records, session_epoch, &[])
    }

    fn unlock_and_open(&self, bytes: &[u8]) -> Result<UnlockedVault, CredentialError> {
        let (session_epoch, retry_epoch, cached) = {
            let state = self.lock_state();
            if let Some((kind, status)) = state.sticky_failure {
                return Err(sticky_error(kind, status));
            }
            (
                state.session_epoch,
                state.retry_epoch,
                state
                    .session
                    .as_ref()
                    .map(|s| (s.kek_id, s.kek.clone())),
            )
        };

        let header = parse_vault_header(bytes).map_err(CredentialError::from)?;
        let kek_id = header.kek_id;

        // 快速路径：已解锁同 kek_id，直接内存中解密最新磁盘镜像，零 Keychain 调用。
        if let Some((cached_id, cached_kek)) = cached {
            if cached_id == kek_id {
                let snapshot = open_vault(&cached_kek, bytes).map_err(CredentialError::from)?;
                self.store_session_if_epoch_matches(
                    session_epoch,
                    kek_id,
                    cached_kek.clone(),
                    snapshot.seq,
                    snapshot.key_set(),
                );
                return Ok(UnlockedVault {
                    kek_id,
                    kek: cached_kek,
                    snapshot,
                    session_epoch,
                });
            }
            self.clear_session_if_present();
        }

        // 无弹窗枚举该 kek_id 的所有副本。
        let copies = self.kek_provider.list_copies(&kek_id)?;
        if copies.is_empty() {
            return Err(CredentialError::kek_missing());
        }

        let current_owner = self.kek_provider.current_owner_tag()?;
        let own_exists = copies.iter().any(|c| c.owner_tag == current_owner);

        if own_exists {
            // 规则：本构建副本存在时，仅读本构建副本；失败立即中止，绝不回退读任何其他构建副本。
            let kek = match self.kek_provider.read_copy(&kek_id, &current_owner) {
                Ok(key) => key,
                Err(error) => {
                    self.latch_if_user_action(&error, retry_epoch);
                    return Err(error);
                }
            };
            let snapshot = open_vault(&kek, bytes).map_err(CredentialError::from)?;
            self.store_session_if_epoch_matches(
                session_epoch,
                kek_id,
                kek.clone(),
                snapshot.seq,
                snapshot.key_set(),
            );
            return Ok(UnlockedVault {
                kek_id,
                kek,
                snapshot,
                session_epoch,
            });
        }

        // 跨构建升级路径：仅选择 mdat 最新的唯一一条外部副本（严格最多 1 次系统授权弹窗）。
        let mut foreign_copies: Vec<&KekCopyMeta> = copies
            .iter()
            .filter(|c| c.owner_tag != current_owner)
            .collect();
        foreign_copies.sort_by(|a, b| {
            b.modified_at
                .cmp(&a.modified_at)
                .then_with(|| b.owner_tag.cmp(&a.owner_tag))
        });
        let newest_foreign = foreign_copies
            .first()
            .ok_or_else(CredentialError::kek_missing)?;

        let kek = match self
            .kek_provider
            .read_copy(&kek_id, &newest_foreign.owner_tag)
        {
            Ok(key) => key,
            Err(error) => {
                self.latch_if_user_action(&error, retry_epoch);
                return Err(error);
            }
        };

        // 先用读出的 KEK 验证打开保险库，确认密钥真实匹配后才静默复制本构建副本。
        let snapshot = open_vault(&kek, bytes).map_err(CredentialError::from)?;

        let own_copy_verified = match self.kek_provider.add_copy(&kek_id, &current_owner, &kek) {
            Ok(()) => {
                let readback = match self.kek_provider.read_copy(&kek_id, &current_owner) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.latch_if_user_action(&error, retry_epoch);
                        return Err(error);
                    }
                };
                if !bool::from(readback.as_slice().ct_eq(kek.as_slice())) {
                    return Err(CredentialError::new(
                        CredentialErrorKind::Os,
                        None,
                        "复制本构建 KEK 副本后读回校验不一致",
                    ));
                }
                true
            }
            Err(error) if error.kind() == CredentialErrorKind::Duplicate => {
                // 并发窗口下本构建副本已存在：重读并常量时间比对确认内容一致。
                let readback = match self.kek_provider.read_copy(&kek_id, &current_owner) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.latch_if_user_action(&error, retry_epoch);
                        return Err(error);
                    }
                };
                if !bool::from(readback.as_slice().ct_eq(kek.as_slice())) {
                    return Err(CredentialError::new(
                        CredentialErrorKind::Os,
                        None,
                        "已存在的本构建 KEK 副本与当前保险库密钥不一致",
                    ));
                }
                true
            }
            Err(_) => {
                // 写本构建副本遇瞬态错误时保留已验证的会话，但绝不清理任何旧副本。
                false
            }
        };

        // 仅在本构建副本已验证落盘后，保留最新 1 份外部副本用于单步回滚，尽最大努力清理更早副本（忽略 -25244）。
        if own_copy_verified && foreign_copies.len() > 1 {
            for obsolete in &foreign_copies[1..] {
                match self.kek_provider.delete_copy(&kek_id, &obsolete.owner_tag) {
                    Ok(()) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            CredentialErrorKind::AclBlocked | CredentialErrorKind::NotFound
                        ) => {}
                    Err(_) => {}
                }
            }
        }

        self.store_session_if_epoch_matches(
            session_epoch,
            kek_id,
            kek.clone(),
            snapshot.seq,
            snapshot.key_set(),
        );
        Ok(UnlockedVault {
            kek_id,
            kek,
            snapshot,
            session_epoch,
        })
    }

    fn take_applicable_prunes(
        &self,
        records: &mut Vec<VaultRecord>,
        exclude_attr: Option<&str>,
    ) -> Vec<String> {
        let pending: HashSet<String> = {
            let state = self.lock_state();
            if state.pending_orphan_prune.is_empty() {
                return Vec::new();
            }
            state.pending_orphan_prune.clone()
        };

        let mut removed = Vec::new();
        records.retain(|rec| {
            if exclude_attr == Some(rec.attr.as_str()) {
                return true;
            }
            if pending.contains(&rec.attr) {
                removed.push(rec.attr.clone());
                false
            } else {
                true
            }
        });

        // 未出现在已认证镜像中的待裁剪键可直接丢弃，无需写盘。
        let absent: Vec<String> = pending
            .into_iter()
            .filter(|k| exclude_attr != Some(k.as_str()) && !removed.contains(k))
            .collect();
        if !absent.is_empty() {
            let mut state = self.lock_state();
            for key in absent {
                state.pending_orphan_prune.remove(&key);
            }
        }
        removed
    }

    fn apply_pending_prunes_on_read(
        &self,
        kek_id: KekId,
        kek: &Zeroizing<[u8; KEK_LEN]>,
        snapshot: &mut VaultSnapshot,
        session_epoch: u64,
    ) {
        let mut candidate_records = snapshot.records.clone();
        let removed = self.take_applicable_prunes(&mut candidate_records, None);
        if removed.is_empty() {
            return;
        }
        let Some(next_seq) = snapshot.seq.checked_add(1) else {
            return;
        };
        if self
            .publish_snapshot(
                kek_id,
                kek,
                next_seq,
                &candidate_records,
                session_epoch,
                &removed,
            )
            .is_ok()
        {
            snapshot.seq = next_seq;
            snapshot.records = candidate_records;
        }
    }

    fn publish_snapshot(
        &self,
        kek_id: KekId,
        kek: &Zeroizing<[u8; KEK_LEN]>,
        seq: u64,
        records: &[VaultRecord],
        session_epoch: u64,
        pruned_keys: &[String],
    ) -> Result<(), CredentialError> {
        // 每次写盘（含重试）均调用 seal_vault 生成全新 32 字节随机 salt。
        let sealed = seal_vault(kek, kek_id, seq, records).map_err(CredentialError::from)?;
        let keys: HashSet<String> = records.iter().map(|r| r.attr.clone()).collect();
        match publish_atomically(&self.vault_path, &sealed) {
            Ok(()) => {
                self.store_session_if_epoch_matches(session_epoch, kek_id, kek.clone(), seq, keys);
                if !pruned_keys.is_empty() {
                    let mut state = self.lock_state();
                    for key in pruned_keys {
                        state.pending_orphan_prune.remove(key);
                    }
                }
                Ok(())
            }
            Err(error) => {
                if !error.is_definitely_pre_rename() {
                    // rename 已成功替换目标文件，内存会话视图需对齐已落盘的新镜像，但仍向上游报告同步失败。
                    self.store_session_if_epoch_matches(
                        session_epoch,
                        kek_id,
                        kek.clone(),
                        seq,
                        keys,
                    );
                    if !pruned_keys.is_empty() {
                        let mut state = self.lock_state();
                        for key in pruned_keys {
                            state.pending_orphan_prune.remove(key);
                        }
                    }
                }
                Err(map_atomic_error(error))
            }
        }
    }
}

impl<K: KekProvider> CredentialStore for VaultStore<K> {
    fn save(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        self.save_record(key, secret, 0, 0, [0u8; 16])
    }

    fn update_existing(&self, key: &CredentialKey, secret: &[u8]) -> Result<(), CredentialError> {
        check_secret_budget(key, secret, true)?;
        let attr = key.attr_account();
        let _op = self.lock_op();
        {
            let mut state = self.lock_state();
            state.pending_orphan_prune.remove(&attr);
            if let Some((kind, status)) = state.sticky_failure {
                return Err(sticky_error(kind, status));
            }
        }

        let Some(bytes) = self.read_vault_bytes()? else {
            self.clear_session_if_present();
            return Err(CredentialError::not_found(None, "待更新的凭据条目不存在"));
        };
        let mut unlocked = self.unlock_and_open(&bytes)?;
        let pruned = self.take_applicable_prunes(&mut unlocked.snapshot.records, Some(&attr));

        let Some(existing) = unlocked
            .snapshot
            .records
            .iter_mut()
            .find(|r| r.attr == attr)
        else {
            return Err(CredentialError::not_found(None, "待更新的凭据条目不存在"));
        };
        existing.secret = Zeroizing::new(secret.to_vec());

        let next_seq = unlocked
            .snapshot
            .seq
            .checked_add(1)
            .ok_or(VaultCodecError::SequenceOverflow)?;
        self.publish_snapshot(
            unlocked.kek_id,
            &unlocked.kek,
            next_seq,
            &unlocked.snapshot.records,
            unlocked.session_epoch,
            &pruned,
        )
    }

    fn load(&self, key: &CredentialKey) -> Result<SecretBuffer, CredentialError> {
        let record = self.load_record(key)?;
        Ok(SecretBuffer::new(record.secret.to_vec()))
    }

    fn delete(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        let attr = key.attr_account();
        let _op = self.lock_op();
        {
            let state = self.lock_state();
            if let Some((kind, status)) = state.sticky_failure {
                return Err(sticky_error(kind, status));
            }
        }

        let Some(bytes) = self.read_vault_bytes()? else {
            self.clear_session_if_present();
            return Ok(false);
        };
        let mut unlocked = self.unlock_and_open(&bytes)?;
        let mut pruned = self.take_applicable_prunes(&mut unlocked.snapshot.records, None);

        let before = unlocked.snapshot.records.len();
        unlocked.snapshot.records.retain(|r| r.attr != attr);
        let removed_target = unlocked.snapshot.records.len() != before;
        if removed_target {
            pruned.push(attr);
        }
        if !removed_target && pruned.is_empty() {
            return Ok(false);
        }

        let next_seq = unlocked
            .snapshot
            .seq
            .checked_add(1)
            .ok_or(VaultCodecError::SequenceOverflow)?;
        self.publish_snapshot(
            unlocked.kek_id,
            &unlocked.kek,
            next_seq,
            &unlocked.snapshot.records,
            unlocked.session_epoch,
            &pruned,
        )?;
        Ok(removed_target)
    }

    fn list_attrs(&self) -> Result<Vec<String>, CredentialError> {
        self.list_attrs_with_completeness().map(|l| l.attrs)
    }

    fn list_attrs_with_completeness(&self) -> Result<CredentialAttrListing, CredentialError> {
        {
            let state = self.lock_state();
            if let Some(session) = state.session.as_ref() {
                let mut attrs: Vec<String> = session.authenticated_keys.iter().cloned().collect();
                attrs.sort();
                return Ok(CredentialAttrListing {
                    attrs,
                    complete: true,
                });
            }
        }

        // 未解锁态不暴露任何明文键；若文件不存在或 KEK 确认 0 副本，则确认为空且完整，否则标记 incomplete。
        let Some(bytes) = self.read_vault_bytes()? else {
            return Ok(CredentialAttrListing {
                attrs: Vec::new(),
                complete: true,
            });
        };
        let header = parse_vault_header(&bytes).map_err(CredentialError::from)?;
        match self.kek_provider.list_copies(&header.kek_id) {
            Ok(copies) if copies.is_empty() => Ok(CredentialAttrListing {
                attrs: Vec::new(),
                complete: true,
            }),
            Ok(_) => Ok(CredentialAttrListing {
                attrs: Vec::new(),
                complete: false,
            }),
            Err(error) if error.kind() == CredentialErrorKind::Unavailable => {
                Ok(CredentialAttrListing {
                    attrs: Vec::new(),
                    complete: false,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn contains(&self, key: &CredentialKey) -> Result<bool, CredentialError> {
        match self.presence(key)? {
            VaultPresence::Saved => Ok(true),
            VaultPresence::Missing => Ok(false),
            VaultPresence::Unknown => Err(CredentialError::unavailable(
                None,
                "凭据保险库尚未解锁，存在性未知",
            )),
        }
    }

    fn contains_presence(&self, key: &CredentialKey) -> Result<CredentialPresence, CredentialError> {
        self.presence(key)
    }

    fn user_retry(&self) {
        VaultStore::user_retry(self);
    }

    fn lock_session(&self) {
        VaultStore::lock_session(self);
    }

    fn queue_orphan_prune(&self, keys: Vec<String>) {
        VaultStore::queue_orphan_prune(self, keys);
    }

    fn authenticated_vault_keys(&self) -> Option<HashSet<String>> {
        self.authenticated_keys()
    }

    fn has_sticky_failure(&self) -> bool {
        VaultStore::has_sticky_failure(self)
    }

    fn defers_orphan_prune(&self) -> bool {
        true
    }
}

fn upsert_record(records: &mut Vec<VaultRecord>, record: VaultRecord) {
    match records.binary_search_by(|r| r.attr.cmp(&record.attr)) {
        Ok(idx) => records[idx] = record,
        Err(idx) => records.insert(idx, record),
    }
}

fn sticky_error(kind: CredentialErrorKind, status: Option<i32>) -> CredentialError {
    match kind {
        CredentialErrorKind::UserCanceled => CredentialError::user_canceled(status),
        CredentialErrorKind::AuthDenied => CredentialError::auth_denied(status),
        _ => CredentialError::new(kind, status, "根密钥访问已被锁定，请手动重试"),
    }
}

fn map_atomic_error(error: AtomicFileError) -> CredentialError {
    match error {
        AtomicFileError::TooLarge { size, limit, .. } => {
            CredentialError::from(VaultCodecError::FileTooLarge {
                size: usize::try_from(size).unwrap_or(usize::MAX),
                limit: usize::try_from(limit).unwrap_or(MAX_VAULT_FILE_BYTES),
            })
        }
        other => CredentialError::new(CredentialErrorKind::Os, None, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_catalog::{generate_account_id, CredentialRole};
    use crate::credential_kek::{KekFault, MemoryKekProvider};
    use std::fs;
    use std::sync::Arc;

    fn private_vault_path(root: &Path) -> PathBuf {
        let config_dir = root.join("config");
        fs::create_dir(&config_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        config_dir.join("credentials.vault")
    }

    fn key_for(account_id: &str, role: CredentialRole, rev: u32) -> CredentialKey {
        CredentialKey::new(account_id.to_string(), role, rev)
    }

    #[test]
    fn wire_format_roundtrip_has_zero_cleartext_keys_and_deterministic_header_layout() {
        let kek = [0x42u8; KEK_LEN];
        let kek_id = KekId::from_bytes([0xABu8; KEK_ID_LEN]);
        let salt = [0x19u8; VAULT_SALT_LEN];
        let id = generate_account_id();
        let attr_a = key_for(&id, CredentialRole::Incoming, 1).attr_account();
        let attr_b = key_for(&id, CredentialRole::OAuthRefresh, 2).attr_account();
        let mut records = vec![
            VaultRecord::new(
                attr_a.clone(),
                RECORD_FLAG_MIGRATED_FROM_LEGACY,
                1_700_000_123,
                [7u8; 16],
                b"super-secret-imap-password".to_vec(),
            ),
            VaultRecord::new(
                attr_b.clone(),
                0,
                0,
                [0u8; 16],
                b"super-secret-oauth-refresh-token".to_vec(),
            ),
        ];
        records.sort_by(|a, b| a.attr.cmp(&b.attr));

        let sealed = seal_vault_with_salt(&kek, kek_id, 7, &salt, &records).unwrap();

        // Exact header offsets & big-endian wire fields.
        assert_eq!(&sealed[0..8], b"FPVAULT1");
        assert_eq!(u16::from_be_bytes([sealed[8], sealed[9]]), 1);
        assert_eq!(u16::from_be_bytes([sealed[10], sealed[11]]), 1);
        assert_eq!(&sealed[12..28], kek_id.as_bytes());
        assert_eq!(u64::from_be_bytes(sealed[28..36].try_into().unwrap()), 7);
        assert_eq!(&sealed[36..68], &salt);
        let ct_len = u32::from_be_bytes(sealed[68..72].try_into().unwrap()) as usize;
        assert_eq!(sealed.len(), VAULT_HEADER_LEN + ct_len + VAULT_TAG_LEN);

        // ZERO cleartext account IDs, roles, revisions, or secrets anywhere in the file!
        assert!(!sealed.windows(id.len()).any(|w| w == id.as_bytes()));
        assert!(!sealed.windows(b"incoming".len()).any(|w| w == b"incoming"));
        assert!(!sealed
            .windows(b"super-secret".len())
            .any(|w| w == b"super-secret"));

        // Fresh CSPRNG salt on every seal_vault() call -> distinct ciphertext even for identical input.
        let s1 = seal_vault(&kek, kek_id, 7, &records).unwrap();
        let s2 = seal_vault(&kek, kek_id, 7, &records).unwrap();
        assert_ne!(&s1[36..68], &s2[36..68], "each write must use a fresh 32B salt");
        assert_ne!(&s1[72..], &s2[72..]);

        // Round-trip open matches exactly.
        let opened = open_vault(&kek, &sealed).unwrap();
        assert_eq!(opened.kek_id, kek_id);
        assert_eq!(opened.seq, 7);
        assert_eq!(opened.records, records);

        // Debug never exposes secret content.
        let rec_debug = format!("{:?}", opened.records[0]);
        assert!(!rec_debug.contains("super-secret"), "{rec_debug}");
        let snap_debug = format!("{opened:?}");
        assert!(!snap_debug.contains("super-secret"), "{snap_debug}");
    }

    #[test]
    fn every_byte_tamper_truncation_trailing_bytes_wrong_kek_and_future_version_fail_closed() {
        let kek = [0x33u8; KEK_LEN];
        let wrong_kek = [0x34u8; KEK_LEN];
        let kek_id = KekId::from_bytes([0x55u8; KEK_ID_LEN]);
        let records = vec![VaultRecord::new(
            format!("{}/incoming/1", generate_account_id()),
            0,
            0,
            [0u8; 16],
            b"secret-payload-value".to_vec(),
        )];
        let sealed = seal_vault(&kek, kek_id, 1, &records).unwrap();

        // Flip every single byte in the entire file (header + ciphertext + tag) -> EVERY one MUST fail!
        for idx in 0..sealed.len() {
            let mut tampered = sealed.clone();
            tampered[idx] ^= 0x01;
            assert!(
                open_vault(&kek, &tampered).is_err(),
                "tampering byte {idx} of {} MUST fail closed",
                sealed.len()
            );
        }

        // Every truncation length -> MUST fail!
        for len in 0..sealed.len() {
            assert!(
                open_vault(&kek, &sealed[..len]).is_err(),
                "truncation to {len} bytes MUST fail closed"
            );
        }

        // Trailing bytes -> MUST fail!
        let mut with_trailing = sealed.clone();
        with_trailing.push(0x00);
        assert_eq!(
            open_vault(&kek, &with_trailing).unwrap_err(),
            VaultCodecError::TrailingBytes
        );

        // Wrong KEK -> MUST fail authentication!
        assert_eq!(
            open_vault(&wrong_kek, &sealed).unwrap_err(),
            VaultCodecError::AuthenticationFailed
        );

        // Future version -> MUST fail closed with UnsupportedVersion!
        let mut future_ver = sealed.clone();
        future_ver[8..10].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(
            open_vault(&kek, &future_ver).unwrap_err(),
            VaultCodecError::UnsupportedVersion(2)
        );

        // Unknown suite -> MUST fail closed with UnsupportedSuite!
        let mut future_suite = sealed.clone();
        future_suite[10..12].copy_from_slice(&99u16.to_be_bytes());
        assert_eq!(
            open_vault(&kek, &future_suite).unwrap_err(),
            VaultCodecError::UnsupportedSuite(99)
        );

        // Invalid magic -> MUST fail closed with InvalidMagic!
        let mut bad_magic = sealed.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            open_vault(&kek, &bad_magic).unwrap_err(),
            VaultCodecError::InvalidMagic
        );
    }

    #[test]
    fn codec_enforces_record_cap_secret_cap_ordering_and_4mib_file_cap() {
        let kek = [0x77u8; KEK_LEN];
        let kek_id = KekId::from_bytes([0x88u8; KEK_ID_LEN]);

        // Unsorted / duplicate records rejected on encode.
        let dup = vec![
            VaultRecord::new("b", 0, 0, [0u8; 16], b"1".to_vec()),
            VaultRecord::new("a", 0, 0, [0u8; 16], b"2".to_vec()),
        ];
        assert_eq!(
            seal_vault(&kek, kek_id, 1, &dup).unwrap_err(),
            VaultCodecError::UnsortedOrDuplicateAttr
        );
        let same = vec![
            VaultRecord::new("a", 0, 0, [0u8; 16], b"1".to_vec()),
            VaultRecord::new("a", 0, 0, [0u8; 16], b"2".to_vec()),
        ];
        assert_eq!(
            seal_vault(&kek, kek_id, 1, &same).unwrap_err(),
            VaultCodecError::UnsortedOrDuplicateAttr
        );

        // Secret > MAX_OAUTH_SECRET_BYTES (16384) rejected.
        let oversize_secret = vec![VaultRecord::new(
            "a",
            0,
            0,
            [0u8; 16],
            vec![b'x'; MAX_OAUTH_SECRET_BYTES + 1],
        )];
        assert!(matches!(
            seal_vault(&kek, kek_id, 1, &oversize_secret),
            Err(VaultCodecError::SecretTooLarge { .. })
        ));

        // > 384 records rejected.
        let too_many: Vec<VaultRecord> = (0..=MAX_VAULT_RECORDS)
            .map(|i| VaultRecord::new(format!("k{i:04}"), 0, 0, [0u8; 16], b"v".to_vec()))
            .collect();
        assert_eq!(
            seal_vault(&kek, kek_id, 1, &too_many).unwrap_err(),
            VaultCodecError::TooManyRecords {
                count: MAX_VAULT_RECORDS + 1,
                limit: MAX_VAULT_RECORDS,
            }
        );

        // 257 records × 16,384B exceeds 4 MiB total file limit -> rejected!
        let over_4mib: Vec<VaultRecord> = (0..257)
            .map(|i| {
                VaultRecord::new(
                    format!("k{i:04}"),
                    0,
                    0,
                    [0u8; 16],
                    vec![0xAAu8; MAX_OAUTH_SECRET_BYTES],
                )
            })
            .collect();
        assert!(matches!(
            seal_vault(&kek, kek_id, 1, &over_4mib),
            Err(VaultCodecError::FileTooLarge { .. })
        ));

        // 64 accounts × (16 KiB OAuth RT + 4 KiB SMTP password) ≈ 1.25 MiB fits well within 4 MiB!
        let mut max_realistic = Vec::with_capacity(128);
        for _ in 0..64 {
            let id = generate_account_id();
            max_realistic.push(VaultRecord::new(
                key_for(&id, CredentialRole::OAuthRefresh, 1).attr_account(),
                0,
                0,
                [0u8; 16],
                vec![0x55u8; MAX_OAUTH_SECRET_BYTES],
            ));
            max_realistic.push(VaultRecord::new(
                key_for(&id, CredentialRole::Outgoing, 1).attr_account(),
                0,
                0,
                [0u8; 16],
                vec![0x66u8; crate::account_catalog::MAX_SECRET_BYTES],
            ));
        }
        max_realistic.sort_by(|a, b| a.attr.cmp(&b.attr));
        let sealed = seal_vault(&kek, kek_id, 1, &max_realistic).unwrap();
        assert!(sealed.len() < MAX_VAULT_FILE_BYTES);
        let opened = open_vault(&kek, &sealed).unwrap();
        assert_eq!(opened.records.len(), 128);
    }

    #[test]
    fn prompt_counting_64_accounts_new_build_same_build_and_cancel_sticky_retry() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = Arc::new(MemoryKekProvider::new("build-v1"));

        // Wrap Arc<MemoryKekProvider> via a thin forwarding adapter so we can inspect counters across restarts.
        #[derive(Clone)]
        struct SharedKek(Arc<MemoryKekProvider>);
        impl KekProvider for SharedKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.0.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.0.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                self.0.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
                key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                self.0.add_copy(kek_id, owner_tag, key)
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.0.delete_copy(kek_id, owner_tag)
            }
        }

        let keys: Vec<CredentialKey> = (0..64)
            .map(|_| key_for(&generate_account_id(), CredentialRole::Incoming, 1))
            .collect();

        // Populate 64 accounts on build-v1.
        let store_v1 = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        assert_eq!(store_v1.presence(&keys[0]).unwrap(), VaultPresence::Missing);
        for (i, k) in keys.iter().enumerate() {
            store_v1
                .save(k, format!("password-{i}").as_bytes())
                .unwrap();
        }
        assert_eq!(kek_provider.prompt_count(), 0);
        assert_eq!(store_v1.presence(&keys[0]).unwrap(), VaultPresence::Saved);

        // 1. Same-build relaunch (build-v1): 0 prompts across all 64 accounts!
        kek_provider.reset_counters();
        let store_v1_relaunch =
            VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        // Before unlock: zero-cleartext presence returns Unknown (vault + KEK exist), incomplete listing.
        assert_eq!(
            store_v1_relaunch.presence(&keys[0]).unwrap(),
            VaultPresence::Unknown
        );
        assert!(!store_v1_relaunch
            .list_attrs_with_completeness()
            .unwrap()
            .complete);
        assert_eq!(kek_provider.prompt_count(), 0);
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v1_relaunch.load(k).unwrap().expose(),
                format!("password-{i}").as_bytes()
            );
        }
        assert_eq!(kek_provider.prompt_count(), 0, "same build must trigger 0 prompts");
        assert_eq!(kek_provider.own_read_count(), 1, "KEK read once per session");
        assert_eq!(
            store_v1_relaunch.presence(&keys[63]).unwrap(),
            VaultPresence::Saved
        );

        // 2. Ad-hoc upgrade to build-v2: EXACTLY 1 prompt across all 64 accounts, then silently adds own copy!
        kek_provider.set_current_owner("build-v2");
        kek_provider.reset_counters();
        let store_v2 = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v2.load(k).unwrap().expose(),
                format!("password-{i}").as_bytes()
            );
        }
        assert_eq!(
            kek_provider.prompt_count(),
            1,
            "64 accounts on new ad-hoc build must trigger EXACTLY 1 prompt"
        );
        let kek_id = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .kek_id;
        assert_eq!(
            kek_provider.owners_for(&kek_id),
            vec!["build-v1".to_string(), "build-v2".to_string()],
            "build-v2 adds own copy and keeps newest previous copy for 1-step rollback"
        );

        // Relaunch build-v2 (even if user had clicked Allow Once on build-v1): 0 prompts!
        kek_provider.reset_counters();
        store_v2.lock_session();
        assert!(!store_v2.is_unlocked());
        assert_eq!(store_v2.presence(&keys[0]).unwrap(), VaultPresence::Unknown);
        assert_eq!(store_v2.load(&keys[0]).unwrap().expose(), b"password-0");
        assert_eq!(kek_provider.prompt_count(), 0);

        // 1-step rollback to build-v1: 0 prompts!
        kek_provider.set_current_owner("build-v1");
        kek_provider.reset_counters();
        let store_v1_back =
            VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        assert_eq!(store_v1_back.load(&keys[0]).unwrap().expose(), b"password-0");
        assert_eq!(kek_provider.prompt_count(), 0);

        // 3. Upgrade to build-v3 with Cancel: EXACTLY 1 prompt across all 64 accounts until explicit user_retry()!
        kek_provider.set_current_owner("build-v3");
        kek_provider.set_enforce_foreign_delete_acl(true); // Simulate macOS E6 (-25244) on older foreign delete
        kek_provider.reset_counters();
        kek_provider.set_one_shot_read_fault(None, KekFault::UserCanceled);

        let store_v3 = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        for k in &keys {
            let err = store_v3.load(k).unwrap_err();
            assert_eq!(err.kind(), CredentialErrorKind::UserCanceled);
        }
        assert_eq!(
            kek_provider.prompt_count(),
            1,
            "Cancel must latch across all 64 accounts with exactly 1 prompt"
        );
        assert!(store_v3.has_sticky_failure());

        // Explicit user_retry() clears sticky failure; next load succeeds with 1 prompt and keeps newest previous copy (build-v2).
        store_v3.user_retry();
        assert!(!store_v3.has_sticky_failure());
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(
                store_v3.load(k).unwrap().expose(),
                format!("password-{i}").as_bytes()
            );
        }
        assert_eq!(kek_provider.prompt_count(), 2);
        // Verify newest foreign copy (build-v2) was read, NOT build-v1!
        let read_owners: Vec<String> = kek_provider
            .read_log()
            .into_iter()
            .map(|(_, o)| o)
            .collect();
        assert_eq!(
            read_owners,
            vec![
                "build-v2".to_string(),
                "build-v2".to_string(),
                "build-v3".to_string()
            ],
            "only newest foreign copy read on cancel + retry, followed by own-copy read-back verify"
        );
    }

    #[test]
    fn own_copy_failure_never_falls_through_to_foreign_copy_and_only_one_foreign_copy_is_tried() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = Arc::new(MemoryKekProvider::new("build-v1"));

        #[derive(Clone)]
        struct SharedKek(Arc<MemoryKekProvider>);
        impl KekProvider for SharedKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.0.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.0.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                self.0.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
                key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                self.0.add_copy(kek_id, owner_tag, key)
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.0.delete_copy(kek_id, owner_tag)
            }
        }

        let k = key_for(&generate_account_id(), CredentialRole::Incoming, 1);
        let store = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        store.save(&k, b"secret").unwrap();
        let kek_id = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .kek_id;
        let raw_kek = *kek_provider.read_copy(&kek_id, "build-v1").unwrap();
        // Seed a second foreign copy (build-v2) alongside build-v1.
        kek_provider.seed_copy(kek_id, "build-v2", raw_kek, 1_700_000_500);

        // 1. Own copy exists (build-v1), fails with AuthDenied -> MUST stop immediately, NEVER try build-v2!
        store.lock_session();
        kek_provider.reset_counters();
        kek_provider.set_read_fault(Some("build-v1"), Some(KekFault::AuthDenied));
        let err = store.load(&k).unwrap_err();
        assert_eq!(err.kind(), CredentialErrorKind::AuthDenied);
        assert_eq!(
            kek_provider.read_log(),
            vec![(kek_id, "build-v1".to_string())],
            "own-copy failure must NEVER fall through to any foreign copy"
        );
        assert_eq!(kek_provider.prompt_count(), 0);

        // 2. New build (build-v3) has two foreign copies (build-v1, build-v2); newest (build-v2) fails Unavailable ->
        //    MUST stop immediately after trying ONLY ONE foreign copy!
        kek_provider.set_read_fault(None, None);
        kek_provider.set_current_owner("build-v3");
        kek_provider.reset_counters();
        kek_provider.set_read_fault(Some("build-v2"), Some(KekFault::Unavailable));
        let store_v3 = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        let err = store_v3.load(&k).unwrap_err();
        assert_eq!(err.kind(), CredentialErrorKind::Unavailable);
        assert_eq!(
            kek_provider.read_log(),
            vec![(kek_id, "build-v2".to_string())],
            "must try ONLY the single newest foreign copy"
        );
        assert!(!store_v3.has_sticky_failure(), "Unavailable does not latch sticky failure");

        // 3. Add collision (-25299) on own copy during upgrade re-reads own copy and verifies match!
        kek_provider.set_read_fault(None, None);
        // Simulate another thread/race already adding build-v3 right before add_copy runs:
        kek_provider.set_one_shot_add_fault(KekFault::Duplicate);
        // Also seed the matching copy for build-v3 AFTER list_copies? Instead, test add_copy Duplicate directly:
        // Seed a distinct store on build-v4 where add_copy hits Duplicate only after we pre-seed?
        // Cleanest: test add_copy race using a wrapper that seeds build-v4 on first add_copy and returns Duplicate!
        struct RacingAddKek {
            inner: Arc<MemoryKekProvider>,
            race_once: std::sync::atomic::AtomicBool,
        }
        impl KekProvider for RacingAddKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.inner.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.inner.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                self.inner.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
                key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                if self.race_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    // Simulate concurrent actor inserting the exact same key first, causing Duplicate!
                    self.inner.add_copy(kek_id, owner_tag, key)?;
                    return Err(CredentialError::duplicate(Some(-25299), "race duplicate"));
                }
                self.inner.add_copy(kek_id, owner_tag, key)
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.inner.delete_copy(kek_id, owner_tag)
            }
        }

        kek_provider.set_one_shot_add_fault(KekFault::Duplicate); // clear previous one-shot by overwriting inner
        let kek_provider2 = Arc::new(MemoryKekProvider::new("build-v1"));
        kek_provider2.seed_copy(kek_id, "build-v1", raw_kek, 100);
        kek_provider2.seed_copy(kek_id, "build-v2", raw_kek, 200);
        kek_provider2.set_current_owner("build-v4");
        let racing = RacingAddKek {
            inner: Arc::clone(&kek_provider2),
            race_once: std::sync::atomic::AtomicBool::new(true),
        };
        let store_v4 = VaultStore::new(vault_path, racing);
        assert_eq!(store_v4.load(&k).unwrap().expose(), b"secret");
        // Verify older copy (build-v1) was pruned while newest previous copy (build-v2) + own (build-v4) remain!
        assert_eq!(
            kek_provider2.owners_for(&kek_id),
            vec!["build-v2".to_string(), "build-v4".to_string()]
        );
    }

    #[test]
    fn orphaned_vault_returns_kek_missing_and_archives_only_on_explicit_save() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = Arc::new(MemoryKekProvider::new("build-v1"));

        #[derive(Clone)]
        struct SharedKek(Arc<MemoryKekProvider>);
        impl KekProvider for SharedKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.0.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.0.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                self.0.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
                key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                self.0.add_copy(kek_id, owner_tag, key)
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.0.delete_copy(kek_id, owner_tag)
            }
        }

        let k1 = key_for(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key_for(&generate_account_id(), CredentialRole::Incoming, 2);
        let store = VaultStore::new(vault_path.clone(), SharedKek(Arc::clone(&kek_provider)));
        store.save(&k1, b"old-secret").unwrap();
        let original_bytes = fs::read(&vault_path).unwrap();
        let old_kek_id = parse_vault_header(&original_bytes).unwrap().kek_id;

        // Wipe Keychain KEK (simulating Keychain reset / new Mac) and restart.
        store.lock_session();
        kek_provider.wipe_all_copies();

        // Presence reports Missing (confirmed 0 KEK copies); load/update/delete return KekMissing and NEVER overwrite!
        assert_eq!(store.presence(&k1).unwrap(), VaultPresence::Missing);
        assert_eq!(
            store.load(&k1).unwrap_err().kind(),
            CredentialErrorKind::KekMissing
        );
        assert_eq!(
            store.update_existing(&k1, b"x").unwrap_err().kind(),
            CredentialErrorKind::KekMissing
        );
        assert_eq!(
            store.delete(&k1).unwrap_err().kind(),
            CredentialErrorKind::KekMissing
        );
        assert_eq!(fs::read(&vault_path).unwrap(), original_bytes);
        assert!(!VaultStore::<SharedKek>::orphaned_vault_path(&vault_path).exists());

        // When Keychain is Unavailable (locked) rather than 0 copies, presence MUST return Unknown (never Missing) and save MUST NOT archive!
        kek_provider.set_list_fault(Some(KekFault::Unavailable));
        assert_eq!(store.presence(&k1).unwrap(), VaultPresence::Unknown);
        assert_eq!(
            store.save(&k2, b"new-secret").unwrap_err().kind(),
            CredentialErrorKind::Unavailable
        );
        assert!(!VaultStore::<SharedKek>::orphaned_vault_path(&vault_path).exists());
        kek_provider.set_list_fault(None);

        // Explicit save when confirmed 0 copies archives old file to credentials.vault.orphaned and initializes a new KEK + vault!
        store.save(&k2, b"new-secret").unwrap();
        let orphaned_path = VaultStore::<SharedKek>::orphaned_vault_path(&vault_path);
        assert_eq!(fs::read(&orphaned_path).unwrap(), original_bytes);
        let new_bytes = fs::read(&vault_path).unwrap();
        let new_kek_id = parse_vault_header(&new_bytes).unwrap().kek_id;
        assert_ne!(new_kek_id, old_kek_id);
        assert_eq!(store.load(&k2).unwrap().expose(), b"new-secret");
        assert_eq!(
            store.load(&k1).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );
    }

    #[test]
    fn future_version_vault_fails_closed_without_rewriting_or_archiving() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = MemoryKekProvider::new("build-v1");
        let store = VaultStore::new(vault_path.clone(), kek_provider);

        let k = key_for(&generate_account_id(), CredentialRole::Incoming, 1);
        store.save(&k, b"v1").unwrap();
        store.lock_session();

        // Replace on-disk vault with future version 99 (preserving 0600 permissions).
        let mut future = fs::read(&vault_path).unwrap();
        future[8..10].copy_from_slice(&99u16.to_be_bytes());
        crate::atomic_file::publish_atomically(&vault_path, &future).unwrap();

        assert!(store.presence(&k).is_err());
        assert!(store.load(&k).is_err());
        assert!(store.save(&k, b"overwrite").is_err());
        assert_eq!(
            fs::read(&vault_path).unwrap(),
            future,
            "future version file must NEVER be rewritten"
        );
        assert!(!VaultStore::<MemoryKekProvider>::orphaned_vault_path(&vault_path).exists());
    }

    #[test]
    fn deferred_orphan_prune_applies_on_next_open_and_save_removes_key_from_prune_list() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = MemoryKekProvider::new("build-v1");
        let store = VaultStore::new(vault_path, kek_provider);

        let id = generate_account_id();
        let k_live = key_for(&id, CredentialRole::Incoming, 1);
        let k_orphan = key_for(&id, CredentialRole::Incoming, 2);
        let k_reused = key_for(&id, CredentialRole::Incoming, 3);

        store.save(&k_live, b"live-secret").unwrap();
        store.save(&k_orphan, b"orphan-secret").unwrap();
        store.save(&k_reused, b"stale-staged").unwrap();

        // Lock session, then queue both k_orphan and k_reused while locked (0 KEK reads!).
        store.lock_session();
        store.kek_provider().reset_counters();
        store.queue_orphan_prune([k_orphan.attr_account(), k_reused.attr_account()]);
        assert_eq!(store.kek_provider().own_read_count(), 0);
        assert_eq!(store.kek_provider().prompt_count(), 0);

        // Reusing revision k_reused via save() removes it from the prune list BEFORE applying prunes!
        store.save(&k_reused, b"fresh-reused-secret").unwrap();

        // k_live and k_reused survive; k_orphan was pruned in the same authenticated write!
        assert_eq!(store.load(&k_live).unwrap().expose(), b"live-secret");
        assert_eq!(
            store.load(&k_reused).unwrap().expose(),
            b"fresh-reused-secret"
        );
        assert_eq!(
            store.load(&k_orphan).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );
        assert_eq!(store.presence(&k_orphan).unwrap(), VaultPresence::Missing);
        assert_eq!(store.presence(&k_reused).unwrap(), VaultPresence::Saved);

        // Also test deferred prune applied on next authenticated load()!
        store.lock_session();
        store.queue_orphan_prune([k_reused.attr_account()]);
        assert_eq!(store.load(&k_live).unwrap().expose(), b"live-secret");
        assert_eq!(
            store.load(&k_reused).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );
    }

    #[test]
    fn oauth_rotation_succeeds_after_unlock_even_if_keychain_subsequently_locks() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = MemoryKekProvider::new("build-v1");
        let store = VaultStore::new(vault_path, kek_provider);

        let k_rt = key_for(&generate_account_id(), CredentialRole::OAuthRefresh, 1);
        store.save(&k_rt, b"rt-initial").unwrap();

        // Simulate macOS login keychain locking mid-session: all KEK calls would fail Unavailable!
        store.kek_provider().set_read_fault(None, Some(KekFault::Unavailable));
        store.kek_provider().set_list_fault(Some(KekFault::Unavailable));
        store.kek_provider().set_add_fault(Some(KekFault::Unavailable));

        // Unlocked session holds 32B KEK in memory -> rotation succeeds with ZERO Keychain calls!
        store.update_existing(&k_rt, b"rt-rotated-1").unwrap();
        assert_eq!(store.load(&k_rt).unwrap().expose(), b"rt-rotated-1");

        // After explicit lock_session(), KEK is zeroized and locked keychain blocks access again.
        store.lock_session();
        assert_eq!(
            store.load(&k_rt).unwrap_err().kind(),
            CredentialErrorKind::Unavailable
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_vault_file_modes_symlinks_and_hardlinks_fail_closed() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let kek_provider = MemoryKekProvider::new("build-v1");
        let store = VaultStore::new(vault_path.clone(), kek_provider);
        let k = key_for(&generate_account_id(), CredentialRole::Incoming, 1);
        store.save(&k, b"secret").unwrap();
        store.lock_session();

        // Mode 0644 rejected
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.load(&k).is_err());
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Hardlink rejected
        let hard = dir.path().join("config/hard.vault");
        fs::hard_link(&vault_path, &hard).unwrap();
        assert!(store.load(&k).is_err());
        fs::remove_file(&hard).unwrap();

        // Symlink rejected
        let link = dir.path().join("config/link.vault");
        symlink(&vault_path, &link).unwrap();
        let link_store = VaultStore::new(link, MemoryKekProvider::new("build-v1"));
        assert!(link_store.load(&k).is_err());
        assert!(link_store.save(&k, b"x").is_err());

        // Missing parent refuses writes without creating an orphan KEK!
        let missing_dir_vault = dir.path().join("no-such-dir/credentials.vault");
        let missing_store = VaultStore::new(missing_dir_vault, MemoryKekProvider::new("build-v1"));
        assert!(missing_store.save(&k, b"x").is_err());
        assert_eq!(missing_store.kek_provider().add_count(), 0);
    }

    #[test]
    fn decoder_rejects_malformed_authenticated_plaintexts_defense_in_depth() {
        let kek = [0x99u8; KEK_LEN];
        let kek_id = KekId::from_bytes([0x12u8; KEK_ID_LEN]);
        let salt = [0x34u8; VAULT_SALT_LEN];

        let seal_raw_plain = |plain: &[u8]| -> Vec<u8> {
            let mut header = [0u8; VAULT_HEADER_LEN];
            header[0..8].copy_from_slice(VAULT_MAGIC);
            header[8..10].copy_from_slice(&VAULT_VERSION_V1.to_be_bytes());
            header[10..12].copy_from_slice(&VAULT_SUITE_V1.to_be_bytes());
            header[12..28].copy_from_slice(kek_id.as_bytes());
            header[28..36].copy_from_slice(&1u64.to_be_bytes());
            header[36..68].copy_from_slice(&salt);
            header[68..72].copy_from_slice(&(plain.len() as u32).to_be_bytes());

            let file_key = derive_file_key(&kek, &kek_id, &salt).unwrap();
            let mut work = plain.to_vec();
            let tag = file_key
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(VAULT_ZERO_NONCE),
                    Aad::from(&header),
                    &mut work,
                )
                .unwrap();
            let mut out = Vec::with_capacity(VAULT_HEADER_LEN + work.len() + VAULT_TAG_LEN);
            out.extend_from_slice(&header);
            out.extend_from_slice(&work);
            out.extend_from_slice(tag.as_ref());
            out
        };

        // 1. count > MAX_VAULT_RECORDS (385)
        let mut plain = Vec::new();
        plain.extend_from_slice(&((MAX_VAULT_RECORDS + 1) as u32).to_be_bytes());
        assert_eq!(
            open_vault(&kek, &seal_raw_plain(&plain)).unwrap_err(),
            VaultCodecError::TooManyRecords {
                count: MAX_VAULT_RECORDS + 1,
                limit: MAX_VAULT_RECORDS,
            }
        );

        // 2. Trailing byte inside authenticated plaintext after count = 0
        let mut plain = vec![0u8; 5];
        plain[4] = 0xFF;
        assert_eq!(
            open_vault(&kek, &seal_raw_plain(&plain)).unwrap_err(),
            VaultCodecError::TrailingBytes
        );

        // 3. Empty attr (attr_len = 0)
        let mut plain = Vec::new();
        plain.extend_from_slice(&1u32.to_be_bytes());
        plain.extend_from_slice(&0u16.to_be_bytes());
        assert!(matches!(
            open_vault(&kek, &seal_raw_plain(&plain)),
            Err(VaultCodecError::InvalidAttr(_))
        ));

        // 4. Invalid UTF-8 attr
        let mut plain = Vec::new();
        plain.extend_from_slice(&1u32.to_be_bytes());
        plain.extend_from_slice(&2u16.to_be_bytes());
        plain.extend_from_slice(&[0xFF, 0xFE]);
        assert!(matches!(
            open_vault(&kek, &seal_raw_plain(&plain)),
            Err(VaultCodecError::InvalidAttr(_))
        ));

        // 5. Unsorted attrs ("b" then "a")
        let push_rec = |buf: &mut Vec<u8>, attr: &str, secret: &[u8]| {
            buf.extend_from_slice(&(attr.len() as u16).to_be_bytes());
            buf.extend_from_slice(attr.as_bytes());
            buf.push(0); // flags
            buf.extend_from_slice(&0i64.to_be_bytes()); // legacy_mdat
            buf.extend_from_slice(&[0u8; 16]); // migrated_launch
            buf.extend_from_slice(&(secret.len() as u32).to_be_bytes());
            buf.extend_from_slice(secret);
        };
        let mut plain = Vec::new();
        plain.extend_from_slice(&2u32.to_be_bytes());
        push_rec(&mut plain, "b", b"1");
        push_rec(&mut plain, "a", b"2");
        assert_eq!(
            open_vault(&kek, &seal_raw_plain(&plain)).unwrap_err(),
            VaultCodecError::UnsortedOrDuplicateAttr
        );

        // 6. Duplicate attrs ("a" then "a")
        let mut plain = Vec::new();
        plain.extend_from_slice(&2u32.to_be_bytes());
        push_rec(&mut plain, "a", b"1");
        push_rec(&mut plain, "a", b"2");
        assert_eq!(
            open_vault(&kek, &seal_raw_plain(&plain)).unwrap_err(),
            VaultCodecError::UnsortedOrDuplicateAttr
        );

        // 7. Secret > MAX_OAUTH_SECRET_BYTES
        let mut plain = Vec::new();
        plain.extend_from_slice(&1u32.to_be_bytes());
        push_rec(&mut plain, "a", &vec![b'z'; MAX_OAUTH_SECRET_BYTES + 1]);
        assert_eq!(
            open_vault(&kek, &seal_raw_plain(&plain)).unwrap_err(),
            VaultCodecError::SecretTooLarge {
                len: MAX_OAUTH_SECRET_BYTES + 1,
                limit: MAX_OAUTH_SECRET_BYTES,
            }
        );

        // 8. Truncated record inside authenticated plaintext
        let mut plain = Vec::new();
        plain.extend_from_slice(&1u32.to_be_bytes());
        plain.extend_from_slice(&1u16.to_be_bytes());
        plain.push(b'a');
        plain.push(0); // missing legacy_mdat + migrated_launch + secret_len
        assert!(matches!(
            open_vault(&kek, &seal_raw_plain(&plain)),
            Err(VaultCodecError::MalformedPlaintext(_))
        ));
    }

    #[test]
    fn sequence_numbers_advance_salts_stay_fresh_delete_and_repeat_orphan_archive_work() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let store = VaultStore::new(vault_path.clone(), MemoryKekProvider::new("build-v1"));
        let k1 = key_for(&generate_account_id(), CredentialRole::Incoming, 1);
        let k2 = key_for(&generate_account_id(), CredentialRole::Outgoing, 1);

        // Delete on absent vault is Ok(false) with zero KEK calls.
        assert!(!store.delete(&k1).unwrap());
        assert_eq!(store.kek_provider().list_count(), 0);
        assert_eq!(store.last_authenticated_seq(), None);

        store.save(&k1, b"p1").unwrap();
        assert_eq!(store.last_authenticated_seq(), Some(1));
        let salt1 = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .salt;

        // Post-rename sync_dir failure still replaces file and retries use a fresh CSPRNG salt.
        let parent = vault_path.parent().unwrap().to_path_buf();
        crate::atomic_file::inject_post_rename_sync_dir_error_for(&parent);
        assert!(store.save(&k2, b"p2").is_err());
        crate::atomic_file::clear_injected_sync_dir_error_for(&parent);
        assert_eq!(store.last_authenticated_seq(), Some(2));
        let salt2 = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .salt;
        assert_ne!(salt1, salt2);

        // Retry save produces seq 3 and a fresh salt3.
        store.save(&k2, b"p2-retry").unwrap();
        assert_eq!(store.last_authenticated_seq(), Some(3));
        let salt3 = parse_vault_header(&fs::read(&vault_path).unwrap())
            .unwrap()
            .salt;
        assert_ne!(salt2, salt3);

        // Delete removes existing key, returns false on second delete.
        assert!(store.delete(&k2).unwrap());
        assert!(!store.delete(&k2).unwrap());
        assert_eq!(store.last_authenticated_seq(), Some(4));

        // Second orphaned recovery replaces existing credentials.vault.orphaned (keeping 1 archived copy).
        store.lock_session();
        store.kek_provider().wipe_all_copies();
        let first_orphan_bytes = fs::read(&vault_path).unwrap();
        store.save(&k1, b"recovered-1").unwrap();
        let orphan_path = VaultStore::<MemoryKekProvider>::orphaned_vault_path(&vault_path);
        assert_eq!(fs::read(&orphan_path).unwrap(), first_orphan_bytes);

        store.lock_session();
        store.kek_provider().wipe_all_copies();
        let second_orphan_bytes = fs::read(&vault_path).unwrap();
        store.save(&k1, b"recovered-2").unwrap();
        assert_eq!(fs::read(&orphan_path).unwrap(), second_orphan_bytes);
        assert_eq!(store.load(&k1).unwrap().expose(), b"recovered-2");
    }

    #[test]
    fn presence_does_not_block_while_secret_load_waits_on_kek_prompt() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct GatedKek {
            inner: MemoryKekProvider,
            entered: Mutex<Option<mpsc::SyncSender<()>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }
        impl KekProvider for GatedKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.inner.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.inner.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                self.inner.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
                key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                self.inner.add_copy(kek_id, owner_tag, key)
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.inner.delete_copy(kek_id, owner_tag)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let k = key_for(&generate_account_id(), CredentialRole::Incoming, 1);

        // Seed vault on build-v1 first.
        let inner = MemoryKekProvider::new("build-v1");
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let gated = GatedKek {
            inner,
            entered: Mutex::new(None),
            release: Mutex::new(None),
        };
        let store = Arc::new(VaultStore::new(vault_path, gated));
        store.save(&k, b"pw").unwrap();
        store.lock_session();

        // Arm the prompt gate for the next read_copy.
        *store.kek_provider().entered.lock().unwrap() = Some(entered_tx);
        *store.kek_provider().release.lock().unwrap() = Some(release_rx);

        let store_load = Arc::clone(&store);
        let k_load = k.clone();
        let handle = std::thread::spawn(move || store_load.load(&k_load));

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("load entered read_copy");

        // While load() is blocked inside read_copy, presence() and list_attrs_with_completeness() MUST NOT block!
        assert_eq!(store.presence(&k).unwrap(), VaultPresence::Unknown);
        assert!(!store.list_attrs_with_completeness().unwrap().complete);

        release_tx.send(()).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().expose(), b"pw");
        assert_eq!(store.presence(&k).unwrap(), VaultPresence::Saved);
    }

    #[test]
    fn duplicate_add_readback_user_action_latches_sticky_failure() {
        struct DuplicateReadbackCancelKek {
            inner: Arc<MemoryKekProvider>,
        }
        impl KekProvider for DuplicateReadbackCancelKek {
            fn current_owner_tag(&self) -> Result<String, CredentialError> {
                self.inner.current_owner_tag()
            }
            fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
                self.inner.list_copies(kek_id)
            }
            fn read_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
                self.inner.read_copy(kek_id, owner_tag)
            }
            fn add_copy(
                &self,
                _kek_id: &KekId,
                _owner_tag: &str,
                _key: &[u8; KEK_LEN],
            ) -> Result<(), CredentialError> {
                Err(CredentialError::duplicate(Some(-25299), "race duplicate"))
            }
            fn delete_copy(
                &self,
                kek_id: &KekId,
                owner_tag: &str,
            ) -> Result<(), CredentialError> {
                self.inner.delete_copy(kek_id, owner_tag)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let vault_path = private_vault_path(dir.path());
        let k = key_for(&generate_account_id(), CredentialRole::Incoming, 1);

        let inner = Arc::new(MemoryKekProvider::new("build-v1"));
        let seed_store = VaultStore::new(
            vault_path.clone(),
            crate::credential_migrating::test_support::SharedMemoryKek(Arc::clone(&inner)),
        );
        seed_store.save(&k, b"pw").unwrap();

        // Upgrade to build-v2: foreign read succeeds, add_copy hits Duplicate,
        // readback of build-v2 hits AuthDenied -> MUST latch sticky failure!
        inner.set_current_owner("build-v2");
        inner.set_read_fault(Some("build-v2"), Some(KekFault::AuthDenied));
        inner.reset_counters();

        let store_v2 = VaultStore::new(
            vault_path,
            DuplicateReadbackCancelKek {
                inner: Arc::clone(&inner),
            },
        );
        let err1 = store_v2.load(&k).unwrap_err();
        assert_eq!(err1.kind(), CredentialErrorKind::AuthDenied);
        assert!(
            store_v2.has_sticky_failure(),
            "Duplicate arm readback AuthDenied MUST latch sticky failure"
        );
        let prompts_after_first = inner.prompt_count();
        // Second load short-circuits with 0 extra KEK prompts!
        let err2 = store_v2.load(&k).unwrap_err();
        assert_eq!(err2.kind(), CredentialErrorKind::AuthDenied);
        assert_eq!(inner.prompt_count(), prompts_after_first);
    }
}
