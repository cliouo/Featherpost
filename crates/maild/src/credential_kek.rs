//! credential_kek：Vault 根密钥（KEK）的跨平台抽象、macOS add-only Keychain 适配器与内存测试替身。
//!
//! 关键安全不变量（ADR-0053）：
//! - **严格 add-only**：本模块内不存在任何 item 修改/覆写接口，根除 macOS `0x200` 分区钥匙串
//!   跨构建静默覆写灾难（E4/E5/E8）；
//! - **独立 service**：固定使用 [`maild_brand::VAULT_KEY_SERVICE`]（`featherpost.account.vault-key.v1`），
//!   与旧逐账号凭据 service 彻底隔离；
//! - **按构建副本命名**：account 属性固定为 `<kek_id_hex_32>/<owner_tag>`，每个构建身份持有独立不可变副本；
//! - **绑定本地用户文件钥匙串**：创建与查询/删除均钉定当前用户默认本地文件钥匙串，永不设置
//!   `kSecAttrSynchronizable`，且严格拒绝任何多条歧义匹配。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::credential::CredentialError;
#[cfg(any(target_os = "macos", test))]
use crate::credential::CredentialErrorKind;

/// 32 字节 AES-256 根密钥（KEK）固定长度。
pub const KEK_LEN: usize = 32;
/// 128 位随机 `KekId` 字节长度。
pub const KEK_ID_LEN: usize = 16;
/// `owner_tag` 的标准十六进制前缀长度（SHA-256 前 8 字节 = 16 位小写十六进制字符）。
pub const OWNER_TAG_HEX_LEN: usize = 16;
/// `owner_tag` 允许的最大字节长度（兼容测试自定义短标签，同时阻止任意长键）。
const MAX_OWNER_TAG_LEN: usize = 64;

/// 128 位随机根密钥标识（非秘密；以 32 位小写十六进制写入 Vault 固定头与 Keychain account 前缀）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KekId([u8; KEK_ID_LEN]);

impl KekId {
    /// 从系统 CSPRNG 生成新的 128 位 `KekId`；随机源失败时 fail-closed 返回错误。
    pub fn generate() -> Result<Self, CredentialError> {
        let mut bytes = [0u8; KEK_ID_LEN];
        getrandom::fill(&mut bytes).map_err(|_| {
            CredentialError::unavailable(None, "系统随机源不可用，无法生成根密钥标识")
        })?;
        Ok(Self(bytes))
    }

    pub const fn from_bytes(bytes: [u8; KEK_ID_LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; KEK_ID_LEN] {
        &self.0
    }

    /// 规范 32 字符小写十六进制编码。
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(KEK_ID_LEN * 2);
        for byte in self.0 {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    /// 严格解析 32 字符小写十六进制编码（拒绝大写、空白或错误长度，确保规范往返唯一）。
    pub fn from_hex(hex: &str) -> Option<Self> {
        let raw = hex.as_bytes();
        if raw.len() != KEK_ID_LEN * 2 {
            return None;
        }
        let mut bytes = [0u8; KEK_ID_LEN];
        for (index, pair) in raw.chunks_exact(2).enumerate() {
            let hi = decode_lower_hex_nibble(pair[0])?;
            let lo = decode_lower_hex_nibble(pair[1])?;
            bytes[index] = (hi << 4) | lo;
        }
        Some(Self(bytes))
    }
}

impl fmt::Debug for KekId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KekId({})", self.to_hex())
    }
}

impl fmt::Display for KekId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// 将任意字节序列压缩为 16 字符小写十六进制 SHA-256 前缀（用作 `owner_tag`）。
pub fn sha256_owner_tag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(OWNER_TAG_HEX_LEN);
    for byte in &digest[..OWNER_TAG_HEX_LEN / 2] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 校验 `owner_tag` 合法性（非空、限长、仅 ASCII 字母数字与 `.` / `_` / `-`，不含 `/` 与控制字符）。
pub fn validate_owner_tag(owner_tag: &str) -> Result<(), CredentialError> {
    if owner_tag.is_empty()
        || owner_tag.len() > MAX_OWNER_TAG_LEN
        || !owner_tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(CredentialError::invalid("KEK owner_tag 格式无效"));
    }
    Ok(())
}

/// 构造规范 Keychain account 属性：`<kek_id_hex>/<owner_tag>`。
pub fn format_kek_account(kek_id: &KekId, owner_tag: &str) -> Result<String, CredentialError> {
    validate_owner_tag(owner_tag)?;
    Ok(format!("{}/{owner_tag}", kek_id.to_hex()))
}

/// 严格解析规范 Keychain account 属性并验证精确往返一致。
pub fn parse_kek_account(attr: &str) -> Option<(KekId, String)> {
    let (kek_hex, owner_tag) = attr.split_once('/')?;
    if owner_tag.contains('/') {
        return None;
    }
    let kek_id = KekId::from_hex(kek_hex)?;
    validate_owner_tag(owner_tag).ok()?;
    let canonical = format!("{}/{owner_tag}", kek_id.to_hex());
    if canonical != attr {
        return None;
    }
    Some((kek_id, owner_tag.to_string()))
}

/// 无弹窗属性查询返回的单个 KEK 副本元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KekCopyMeta {
    pub kek_id: KekId,
    pub owner_tag: String,
    /// Keychain `kSecAttrModificationDate`（`mdat`）对应的 Unix 秒级时间戳。
    pub modified_at: Option<i64>,
}

/// 平台无关的 KEK 存储提供者契约（严格 add-only：仅枚举属性、读副本、新增副本、删除副本）。
pub trait KekProvider: Send + Sync {
    /// 返回当前运行二进制的稳定属主标签（Team ID 存在时为 Designated Requirement 哈希前缀，
    /// ad-hoc 构建为 cdhash 哈希前缀，未签名开发/测试二进制为确定性回退标签）。
    fn current_owner_tag(&self) -> Result<String, CredentialError>;

    /// 无弹窗枚举指定 `kek_id` 下的所有 KEK 副本元数据（含 `mdat`）。
    /// 若检测到重复 `(kek_id, owner_tag)` 歧义条目，必须 fail-closed 返回错误。
    fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError>;

    /// 读取指定 `(kek_id, owner_tag)` 副本的 32 字节根密钥；多条歧义匹配或错误长度均 fail-closed。
    fn read_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
    ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError>;

    /// 严格新增（add-only）指定 `(kek_id, owner_tag)` 的 32 字节根密钥；已存在时返回 `Duplicate`，绝不覆写。
    fn add_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
        key: &[u8; KEK_LEN],
    ) -> Result<(), CredentialError>;

    /// 删除指定 `(kek_id, owner_tag)` 副本；跨构建 ACL 拒绝映射为 `AclBlocked`（`-25244`）。
    fn delete_copy(&self, kek_id: &KekId, owner_tag: &str) -> Result<(), CredentialError>;
}

// —— macOS OSStatus 映射（跨平台单测覆盖） ——

#[cfg(any(target_os = "macos", test))]
const ERR_SEC_SUCCESS: i32 = 0;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_USER_CANCELED: i32 = -128;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_INVALID_OWNER_EDIT: i32 = -25244;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_NOT_AVAILABLE: i32 = -25291;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_AUTH_FAILED: i32 = -25293;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_DUPLICATE_ITEM: i32 = -25299;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

/// 将 macOS Security.framework OSStatus 映射为 KEK 路径稳定错误分类。
#[cfg(any(target_os = "macos", test))]
pub fn map_kek_os_status_code(code: i32) -> CredentialErrorKind {
    match code {
        ERR_SEC_USER_CANCELED => CredentialErrorKind::UserCanceled,
        ERR_SEC_AUTH_FAILED => CredentialErrorKind::AuthDenied,
        ERR_SEC_INVALID_OWNER_EDIT => CredentialErrorKind::AclBlocked,
        ERR_SEC_ITEM_NOT_FOUND => CredentialErrorKind::NotFound,
        ERR_SEC_DUPLICATE_ITEM => CredentialErrorKind::Duplicate,
        ERR_SEC_INTERACTION_NOT_ALLOWED | ERR_SEC_NOT_AVAILABLE => {
            CredentialErrorKind::Unavailable
        }
        _ => CredentialErrorKind::Os,
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn map_kek_os_status_error(code: i32) -> CredentialError {
    match map_kek_os_status_code(code) {
        CredentialErrorKind::UserCanceled => CredentialError::user_canceled(Some(code)),
        CredentialErrorKind::AuthDenied => CredentialError::auth_denied(Some(code)),
        CredentialErrorKind::AclBlocked => CredentialError::acl_blocked(Some(code)),
        CredentialErrorKind::NotFound => {
            CredentialError::not_found(Some(code), "系统钥匙串中未找到对应 KEK 副本")
        }
        CredentialErrorKind::Duplicate => {
            CredentialError::duplicate(Some(code), "系统钥匙串中已存在同标识 KEK 副本")
        }
        CredentialErrorKind::Unavailable => {
            CredentialError::unavailable(Some(code), "系统钥匙串已锁定或当前不可交互")
        }
        other => CredentialError::new(other, Some(code), "Keychain KEK 操作失败"),
    }
}

// —— macOS 直接 CoreFoundation / Security.framework FFI（严格无 item update 符号） ——

#[cfg(target_os = "macos")]
mod macos_ffi {
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::ptr;

    use zeroize::Zeroizing;

    use super::{
        format_kek_account, map_kek_os_status_error, parse_kek_account, sha256_owner_tag,
        KekCopyMeta, KekId, ERR_SEC_ITEM_NOT_FOUND, ERR_SEC_SUCCESS, KEK_LEN,
    };
    use crate::credential::CredentialError;
#[cfg(any(target_os = "macos", test))]
use crate::credential::CredentialErrorKind;

    #[repr(C)]
    struct CfOpaque {
        _private: [u8; 0],
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    /// Apple `CFAbsoluteTime` 纪元（2001-01-01T00:00:00Z）相对 Unix 纪元（1970-01-01T00:00:00Z）的秒偏移。
    const CF_ABSOLUTE_TIME_INTERVAL_SINCE_1970: f64 = 978_307_200.0;
    const ERR_SEC_PARAM: i32 = -50;
    const ERR_SEC_CS_UNSIGNED: i32 = -67062;

    const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;
    const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
    const K_SEC_CS_DYNAMIC_INFORMATION: u32 = 1 << 3;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFAllocatorDefault: *const c_void;
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: CfOpaque;
        static kCFTypeDictionaryValueCallBacks: CfOpaque;
        static kCFTypeArrayCallBacks: CfOpaque;

        fn CFRelease(cf: *const c_void);
        fn CFGetTypeID(cf: *const c_void) -> usize;

        fn CFArrayGetTypeID() -> usize;
        fn CFArrayCreate(
            allocator: *const c_void,
            values: *const *const c_void,
            num_values: isize,
            callbacks: *const CfOpaque,
        ) -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;

        fn CFDictionaryGetTypeID() -> usize;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const CfOpaque,
            value_callbacks: *const CfOpaque,
        ) -> *const c_void;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;

        fn CFStringGetTypeID() -> usize;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFStringGetLength(string: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut u8,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;

        fn CFDataGetTypeID() -> usize;
        fn CFDataCreate(alloc: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
        fn CFDataGetLength(data: *const c_void) -> isize;
        fn CFDataGetBytePtr(data: *const c_void) -> *const u8;

        fn CFDateGetTypeID() -> usize;
        fn CFDateGetAbsoluteTime(date: *const c_void) -> f64;
    }

    // 关键安全不变量：仅声明 add / query / delete 与代码签名查询符号，绝不声明或链接任何覆写符号。
    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: *const c_void;
        static kSecClassGenericPassword: *const c_void;
        static kSecAttrService: *const c_void;
        static kSecAttrAccount: *const c_void;
        static kSecAttrLabel: *const c_void;
        static kSecAttrModificationDate: *const c_void;
        static kSecValueData: *const c_void;
        static kSecReturnData: *const c_void;
        static kSecReturnAttributes: *const c_void;
        static kSecMatchLimit: *const c_void;
        static kSecMatchLimitOne: *const c_void;
        static kSecMatchLimitAll: *const c_void;
        static kSecMatchSearchList: *const c_void;
        static kSecUseKeychain: *const c_void;

        static kSecCodeInfoTeamIdentifier: *const c_void;
        static kSecCodeInfoUnique: *const c_void;

        fn SecKeychainCopyDefault(keychain: *mut *const c_void) -> i32;
        fn SecItemAdd(attributes: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemCopyMatching(query: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemDelete(query: *const c_void) -> i32;

        fn SecCodeCopySelf(flags: u32, self_code: *mut *const c_void) -> i32;
        fn SecCodeCopySigningInformation(
            code: *const c_void,
            flags: u32,
            information: *mut *const c_void,
        ) -> i32;
        fn SecCodeCopyDesignatedRequirement(
            code: *const c_void,
            flags: u32,
            requirement: *mut *const c_void,
        ) -> i32;
        fn SecRequirementCopyData(
            requirement: *const c_void,
            flags: u32,
            data: *mut *const c_void,
        ) -> i32;
    }

    struct CfOwned(*const c_void);

    impl CfOwned {
        fn new(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was obtained from a CoreFoundation Create/Copy-rule API.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> Option<CfOwned> {
        let len = isize::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes; CF copies them.
        let ptr = unsafe {
            CFStringCreateWithBytes(
                kCFAllocatorDefault,
                s.as_ptr(),
                len,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        CfOwned::new(ptr)
    }

    fn cf_data(bytes: &[u8]) -> Option<CfOwned> {
        let len = isize::try_from(bytes.len()).ok()?;
        // SAFETY: `bytes.as_ptr()` is valid for `len` bytes; CF copies them.
        let ptr = unsafe { CFDataCreate(kCFAllocatorDefault, bytes.as_ptr(), len) };
        CfOwned::new(ptr)
    }

    fn cf_array(values: &[*const c_void]) -> Option<CfOwned> {
        let count = isize::try_from(values.len()).ok()?;
        // SAFETY: `values` contains `count` valid CFTypeRefs and standard retain/release callbacks.
        let ptr = unsafe {
            CFArrayCreate(
                kCFAllocatorDefault,
                values.as_ptr(),
                count,
                &raw const kCFTypeArrayCallBacks,
            )
        };
        CfOwned::new(ptr)
    }

    fn cf_dictionary(pairs: &[(*const c_void, *const c_void)]) -> Option<CfOwned> {
        let count = isize::try_from(pairs.len()).ok()?;
        let mut keys: Vec<*const c_void> = Vec::with_capacity(pairs.len());
        let mut vals: Vec<*const c_void> = Vec::with_capacity(pairs.len());
        for &(k, v) in pairs {
            keys.push(k);
            vals.push(v);
        }
        // SAFETY: `keys` and `vals` contain `count` valid CFTypeRefs and standard callbacks.
        let ptr = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                count,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        };
        CfOwned::new(ptr)
    }

    fn cf_string_to_rust(ptr: *const c_void) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null CFTypeRef; we verify its runtime CFTypeID before reading.
        unsafe {
            if CFGetTypeID(ptr) != CFStringGetTypeID() {
                return None;
            }
            let len = CFStringGetLength(ptr);
            if len < 0 {
                return None;
            }
            let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
            if max_bytes < 0 {
                return None;
            }
            let buf_len = usize::try_from(max_bytes).ok()?.checked_add(1)?;
            let mut buf = vec![0u8; buf_len];
            let ok = CFStringGetCString(
                ptr,
                buf.as_mut_ptr(),
                isize::try_from(buf_len).ok()?,
                K_CF_STRING_ENCODING_UTF8,
            );
            if ok == 0 {
                return None;
            }
            let nul = buf.iter().position(|&b| b == 0)?;
            buf.truncate(nul);
            String::from_utf8(buf).ok()
        }
    }

    fn cf_data_to_vec(ptr: *const c_void) -> Option<Vec<u8>> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null CFTypeRef; we verify CFDataGetTypeID before inspecting bytes.
        unsafe {
            if CFGetTypeID(ptr) != CFDataGetTypeID() {
                return None;
            }
            let len = CFDataGetLength(ptr);
            let len_usize = usize::try_from(len).ok()?;
            if len_usize == 0 {
                return Some(Vec::new());
            }
            let bytes = CFDataGetBytePtr(ptr);
            if bytes.is_null() {
                return None;
            }
            Some(std::slice::from_raw_parts(bytes, len_usize).to_vec())
        }
    }

    fn cf_date_to_unix_secs(ptr: *const c_void) -> Option<i64> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null CFTypeRef; we verify CFDateGetTypeID before reading.
        unsafe {
            if CFGetTypeID(ptr) != CFDateGetTypeID() {
                return None;
            }
            let abs = CFDateGetAbsoluteTime(ptr);
            if !abs.is_finite() {
                return None;
            }
            Some((abs + CF_ABSOLUTE_TIME_INTERVAL_SINCE_1970).floor() as i64)
        }
    }

    fn default_file_keychain() -> Result<CfOwned, CredentialError> {
        let mut kc: *const c_void = ptr::null();
        // SAFETY: `SecKeychainCopyDefault` writes an owned SecKeychainRef on success.
        let status = unsafe { SecKeychainCopyDefault(&mut kc) };
        if status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(status));
        }
        CfOwned::new(kc)
            .ok_or_else(|| CredentialError::unavailable(None, "无法获取当前用户默认本地文件钥匙串"))
    }

    fn default_search_list() -> Result<(CfOwned, CfOwned), CredentialError> {
        let kc = default_file_keychain()?;
        let search_list = cf_array(&[kc.as_ptr()])
            .ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;
        Ok((kc, search_list))
    }

    fn count_exact_matches(
        service: &str,
        account: &str,
        search_list: &CfOwned,
    ) -> Result<usize, CredentialError> {
        let (Some(cf_service), Some(cf_account)) = (cf_string(service), cf_string(account)) else {
            return Err(map_kek_os_status_error(ERR_SEC_PARAM));
        };
        // 仅查属性（kSecReturnAttributes），零解密弹窗，使用 kSecMatchLimitAll 检出歧义重复项。
        // SAFETY: immutable Security/CF constant refs.
        let Some(query) = (unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecAttrAccount, cf_account.as_ptr()),
                (kSecMatchSearchList, search_list.as_ptr()),
                (kSecMatchLimit, kSecMatchLimitAll),
                (kSecReturnAttributes, kCFBooleanTrue),
            ])
        }) else {
            return Err(map_kek_os_status_error(ERR_SEC_PARAM));
        };

        let mut raw_result: *const c_void = ptr::null();
        // SAFETY: `query` is a valid CFDictionaryRef; `raw_result` receives an owned CFTypeRef.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut raw_result) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(0);
        }
        if status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(status));
        }
        let Some(result) = CfOwned::new(raw_result) else {
            return Err(CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "Keychain 属性查询返回空结果",
            ));
        };
        // SAFETY: `result` is a valid owned CFTypeRef.
        unsafe {
            let tid = CFGetTypeID(result.as_ptr());
            if tid == CFArrayGetTypeID() {
                let count = CFArrayGetCount(result.as_ptr());
                usize::try_from(count).map_err(|_| {
                    CredentialError::new(CredentialErrorKind::Os, None, "Keychain 匹配计数无效")
                })
            } else if tid == CFDictionaryGetTypeID() {
                Ok(1)
            } else {
                Err(CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "Keychain 属性查询返回未知对象类型",
                ))
            }
        }
    }

    pub(super) fn list_copies(
        service: &str,
        kek_id: &KekId,
    ) -> Result<Vec<KekCopyMeta>, CredentialError> {
        let (_kc, search_list) = default_search_list()?;
        let cf_service =
            cf_string(service).ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;
        // 无弹窗属性查询：绝不请求 kSecReturnData / kSecReturnRef；绝不设置 kSecAttrSynchronizable。
        // SAFETY: immutable Security/CF constant refs.
        let query = unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecMatchSearchList, search_list.as_ptr()),
                (kSecMatchLimit, kSecMatchLimitAll),
                (kSecReturnAttributes, kCFBooleanTrue),
            ])
        }
        .ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;

        let mut raw_result: *const c_void = ptr::null();
        // SAFETY: valid CFDictionaryRef query; `raw_result` receives an owned CFTypeRef.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut raw_result) };
        if status == ERR_SEC_ITEM_NOT_FOUND {
            return Ok(Vec::new());
        }
        if status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(status));
        }
        let result = CfOwned::new(raw_result).ok_or_else(|| {
            CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "Keychain KEK 属性枚举返回空结果",
            )
        })?;

        let mut copies = Vec::new();
        let mut seen_owners = HashSet::new();

        let mut inspect_dict = |dict_ptr: *const c_void| -> Result<(), CredentialError> {
            // SAFETY: verify CFDictionary type before inspecting keys.
            unsafe {
                if dict_ptr.is_null() || CFGetTypeID(dict_ptr) != CFDictionaryGetTypeID() {
                    return Err(CredentialError::new(
                        CredentialErrorKind::Os,
                        None,
                        "Keychain KEK 属性枚举包含非字典元素",
                    ));
                }
                let acct_val = CFDictionaryGetValue(dict_ptr, kSecAttrAccount);
                let Some(acct) = cf_string_to_rust(acct_val) else {
                    return Err(CredentialError::new(
                        CredentialErrorKind::Os,
                        None,
                        "Keychain KEK 属性条目缺少有效的 account 字段",
                    ));
                };
                if let Some((item_kek_id, owner_tag)) = parse_kek_account(&acct) {
                    if item_kek_id == *kek_id {
                        if !seen_owners.insert(owner_tag.clone()) {
                            return Err(CredentialError::duplicate(
                                None,
                                "检测到多条重复的 KEK 副本，已拒绝歧义匹配",
                            ));
                        }
                        let mdat_val = CFDictionaryGetValue(dict_ptr, kSecAttrModificationDate);
                        let modified_at = cf_date_to_unix_secs(mdat_val);
                        copies.push(KekCopyMeta {
                            kek_id: item_kek_id,
                            owner_tag,
                            modified_at,
                        });
                    }
                }
                Ok(())
            }
        };

        // SAFETY: `result` is an owned CFTypeRef returned by SecItemCopyMatching.
        unsafe {
            let tid = CFGetTypeID(result.as_ptr());
            if tid == CFArrayGetTypeID() {
                let count = CFArrayGetCount(result.as_ptr());
                for idx in 0..count {
                    let elem = CFArrayGetValueAtIndex(result.as_ptr(), idx);
                    inspect_dict(elem)?;
                }
            } else if tid == CFDictionaryGetTypeID() {
                inspect_dict(result.as_ptr())?;
            } else {
                return Err(CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "Keychain KEK 属性枚举返回未知对象类型",
                ));
            }
        }
        Ok(copies)
    }

    pub(super) fn read_copy(
        service: &str,
        kek_id: &KekId,
        owner_tag: &str,
    ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
        let account = format_kek_account(kek_id, owner_tag)?;
        let (_kc, search_list) = default_search_list()?;

        // 先执行无弹窗属性计数，拒绝缺失（零弹窗）或多条歧义重复项（零弹窗）。
        match count_exact_matches(service, &account, &search_list)? {
            0 => {
                return Err(CredentialError::not_found(
                    Some(ERR_SEC_ITEM_NOT_FOUND),
                    "系统钥匙串中未找到对应 KEK 副本",
                ))
            }
            1 => {}
            _ => {
                return Err(CredentialError::duplicate(
                    None,
                    "系统钥匙串中存在多条歧义 KEK 匹配，已拒绝读取",
                ))
            }
        }

        let (Some(cf_service), Some(cf_account)) = (cf_string(service), cf_string(&account)) else {
            return Err(map_kek_os_status_error(ERR_SEC_PARAM));
        };
        // macOS 文件钥匙串禁止将 kSecMatchLimitAll 与 kSecReturnData=true 组合（返回 -50 errSecParam）；
        // 歧义重复项已由上方无弹窗 count_exact_matches 检出，此处使用 kSecMatchLimitOne 直接返回单个 CFData。
        // SAFETY: immutable Security/CF constant refs.
        let query = unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecAttrAccount, cf_account.as_ptr()),
                (kSecMatchSearchList, search_list.as_ptr()),
                (kSecMatchLimit, kSecMatchLimitOne),
                (kSecReturnData, kCFBooleanTrue),
            ])
        }
        .ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;

        let mut raw_result: *const c_void = ptr::null();
        // SAFETY: valid CFDictionaryRef query; `raw_result` receives an owned CFTypeRef.
        let status = unsafe { SecItemCopyMatching(query.as_ptr(), &mut raw_result) };
        if status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(status));
        }
        let result = CfOwned::new(raw_result).ok_or_else(|| {
            CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "Keychain KEK 读取返回空数据",
            )
        })?;

        // kSecMatchLimitOne + kSecReturnData=true 直接返回单个 CFDataRef（不经 CFArray 包装）。
        let raw = Zeroizing::new(cf_data_to_vec(result.as_ptr()).ok_or_else(|| {
            CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "Keychain KEK 读取返回非预期对象类型",
            )
        })?);
        if raw.len() != KEK_LEN {
            return Err(CredentialError::invalid(format!(
                "KEK 字节长度无效（期望 {KEK_LEN} 字节，实际 {} 字节）",
                raw.len()
            )));
        }
        let mut key = Zeroizing::new([0u8; KEK_LEN]);
        key.copy_from_slice(&raw);
        Ok(key)
    }

    pub(super) fn add_copy(
        service: &str,
        kek_id: &KekId,
        owner_tag: &str,
        key: &[u8; KEK_LEN],
    ) -> Result<(), CredentialError> {
        let account = format_kek_account(kek_id, owner_tag)?;
        let kc = default_file_keychain()?;
        let label = format!("{} Vault Key", maild_brand::PRODUCT_NAME);
        let (Some(cf_service), Some(cf_account), Some(cf_label), Some(cf_secret)) = (
            cf_string(service),
            cf_string(&account),
            cf_string(&label),
            cf_data(key),
        ) else {
            return Err(map_kek_os_status_error(ERR_SEC_PARAM));
        };
        // 严格 add-only（SecItemAdd），钉定本地用户文件钥匙串，永不设置 kSecAttrSynchronizable。
        // SAFETY: immutable Security/CF constant refs and valid owned CF objects.
        let attrs = unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecAttrAccount, cf_account.as_ptr()),
                (kSecAttrLabel, cf_label.as_ptr()),
                (kSecValueData, cf_secret.as_ptr()),
                (kSecUseKeychain, kc.as_ptr()),
            ])
        }
        .ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;

        // SAFETY: `attrs` is a valid CFDictionaryRef; NULL result skips returning item ref.
        let status = unsafe { SecItemAdd(attrs.as_ptr(), ptr::null_mut()) };
        if status == ERR_SEC_SUCCESS {
            Ok(())
        } else {
            Err(map_kek_os_status_error(status))
        }
    }

    pub(super) fn delete_copy(
        service: &str,
        kek_id: &KekId,
        owner_tag: &str,
    ) -> Result<(), CredentialError> {
        let account = format_kek_account(kek_id, owner_tag)?;
        let (_kc, search_list) = default_search_list()?;

        // 先检查精确匹配数量，绝不删除多条歧义条目。
        match count_exact_matches(service, &account, &search_list)? {
            0 => {
                return Err(CredentialError::not_found(
                    Some(ERR_SEC_ITEM_NOT_FOUND),
                    "系统钥匙串中未找到对应 KEK 副本",
                ))
            }
            1 => {}
            _ => {
                return Err(CredentialError::duplicate(
                    None,
                    "系统钥匙串中存在多条歧义 KEK 匹配，已拒绝删除",
                ))
            }
        }

        let (Some(cf_service), Some(cf_account)) = (cf_string(service), cf_string(&account)) else {
            return Err(map_kek_os_status_error(ERR_SEC_PARAM));
        };
        // SAFETY: immutable Security/CF constant refs.
        let query = unsafe {
            cf_dictionary(&[
                (kSecClass, kSecClassGenericPassword),
                (kSecAttrService, cf_service.as_ptr()),
                (kSecAttrAccount, cf_account.as_ptr()),
                (kSecMatchSearchList, search_list.as_ptr()),
            ])
        }
        .ok_or_else(|| map_kek_os_status_error(ERR_SEC_PARAM))?;

        // SAFETY: `query` is a valid CFDictionaryRef.
        let status = unsafe { SecItemDelete(query.as_ptr()) };
        if status == ERR_SEC_SUCCESS {
            Ok(())
        } else {
            Err(map_kek_os_status_error(status))
        }
    }

    fn unsigned_dev_owner_tag() -> String {
        let mut seed = Vec::from(b"featherpost.unsigned-dev-owner.v1:".as_slice());
        if let Ok(exe) = std::env::current_exe() {
            seed.extend_from_slice(exe.as_os_str().as_encoded_bytes());
        }
        sha256_owner_tag(&seed)
    }

    pub(super) fn current_owner_tag() -> Result<String, CredentialError> {
        let mut self_code_raw: *const c_void = ptr::null();
        // SAFETY: `SecCodeCopySelf` returns an owned SecCodeRef for the running process.
        let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut self_code_raw) };
        if status == ERR_SEC_CS_UNSIGNED {
            return Ok(unsigned_dev_owner_tag());
        }
        if status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(status));
        }
        let self_code = CfOwned::new(self_code_raw).ok_or_else(|| {
            CredentialError::new(CredentialErrorKind::Os, None, "SecCodeCopySelf 返回空句柄")
        })?;

        let mut info_raw: *const c_void = ptr::null();
        // SAFETY: `self_code` is a live SecCodeRef; request Signing (Team ID) + Dynamic + generic (cdhash).
        let info_status = unsafe {
            SecCodeCopySigningInformation(
                self_code.as_ptr(),
                K_SEC_CS_SIGNING_INFORMATION | K_SEC_CS_DYNAMIC_INFORMATION,
                &mut info_raw,
            )
        };
        if info_status == ERR_SEC_CS_UNSIGNED {
            return Ok(unsigned_dev_owner_tag());
        }
        if info_status != ERR_SEC_SUCCESS {
            return Err(map_kek_os_status_error(info_status));
        }
        let info = CfOwned::new(info_raw).ok_or_else(|| {
            CredentialError::new(
                CredentialErrorKind::Os,
                None,
                "SecCodeCopySigningInformation 返回空字典",
            )
        })?;

        // 1. 若存在非空 Team Identifier（Developer ID / Apple 正式签名），
        //    对 Designated Requirement 字节取 SHA-256 前 16 位 hex，确保同团队后续版本自动复用同一副本。
        let team_id = unsafe {
            let val = CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoTeamIdentifier);
            cf_string_to_rust(val)
        };
        if team_id.as_deref().is_some_and(|s| !s.is_empty()) {
            let mut req_raw: *const c_void = ptr::null();
            // SAFETY: `self_code` is valid; returns an owned SecRequirementRef.
            let req_status = unsafe {
                SecCodeCopyDesignatedRequirement(
                    self_code.as_ptr(),
                    K_SEC_CS_DEFAULT_FLAGS,
                    &mut req_raw,
                )
            };
            if req_status != ERR_SEC_SUCCESS {
                return Err(map_kek_os_status_error(req_status));
            }
            let req = CfOwned::new(req_raw).ok_or_else(|| {
                CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "SecCodeCopyDesignatedRequirement 返回空对象",
                )
            })?;

            let mut req_data_raw: *const c_void = ptr::null();
            // SAFETY: `req` is a valid SecRequirementRef; returns an owned CFDataRef.
            let data_status = unsafe {
                SecRequirementCopyData(req.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut req_data_raw)
            };
            if data_status != ERR_SEC_SUCCESS {
                return Err(map_kek_os_status_error(data_status));
            }
            let req_data = CfOwned::new(req_data_raw).ok_or_else(|| {
                CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "SecRequirementCopyData 返回空数据",
                )
            })?;
            let bytes = cf_data_to_vec(req_data.as_ptr()).ok_or_else(|| {
                CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "Designated Requirement 数据无效",
                )
            })?;
            if bytes.is_empty() {
                return Err(CredentialError::new(
                    CredentialErrorKind::Os,
                    None,
                    "Designated Requirement 数据为空",
                ));
            }
            return Ok(sha256_owner_tag(&bytes));
        }

        // 2. 否则（ad-hoc 预览构建等无 Team ID 签名）使用 kSecCodeInfoUnique（cdhash）的 SHA-256 前 16 位 hex。
        let cdhash = unsafe {
            let val = CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoUnique);
            cf_data_to_vec(val)
        };
        if let Some(bytes) = cdhash.filter(|b| !b.is_empty()) {
            return Ok(sha256_owner_tag(&bytes));
        }

        // 3. 仅未签名开发/测试二进制回退到确定性本地派生标签。
        Ok(unsigned_dev_owner_tag())
    }
}

/// macOS 生产 KEK 提供者：通过直接 CoreFoundation / Security FFI 访问本地文件钥匙串。
///
/// 严格 add-only（不暴露任何 item 修改接口），固定钉定本地用户默认文件钥匙串，永不开启同步。
#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct MacosKekProvider {
    service: String,
}

#[cfg(target_os = "macos")]
impl Default for MacosKekProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl MacosKekProvider {
    pub fn new() -> Self {
        Self {
            service: maild_brand::VAULT_KEY_SERVICE.to_string(),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }
}

#[cfg(target_os = "macos")]
impl KekProvider for MacosKekProvider {
    fn current_owner_tag(&self) -> Result<String, CredentialError> {
        macos_ffi::current_owner_tag()
    }

    fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
        macos_ffi::list_copies(&self.service, kek_id)
    }

    fn read_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
    ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
        macos_ffi::read_copy(&self.service, kek_id, owner_tag)
    }

    fn add_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
        key: &[u8; KEK_LEN],
    ) -> Result<(), CredentialError> {
        macos_ffi::add_copy(&self.service, kek_id, owner_tag, key)
    }

    fn delete_copy(&self, kek_id: &KekId, owner_tag: &str) -> Result<(), CredentialError> {
        macos_ffi::delete_copy(&self.service, kek_id, owner_tag)
    }
}

// —— 跨平台内存 KEK 测试替身（支持跨构建模拟、弹窗计数、歧义项与故障注入） ——

#[derive(Clone)]
struct MemoryKekEntry {
    kek_id: KekId,
    owner_tag: String,
    key: Zeroizing<[u8; KEK_LEN]>,
    modified_at: i64,
    /// 创建该条目的构建身份（用于模拟 macOS `0x200` 分区 ACL）。
    created_by: String,
}

/// 可注入的 KEK 故障类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KekFault {
    UserCanceled,
    AuthDenied,
    Unavailable,
    Duplicate,
    AclBlocked,
    AmbiguousMatch,
}

impl KekFault {
    fn into_error(self) -> CredentialError {
        match self {
            KekFault::UserCanceled => CredentialError::user_canceled(Some(-128)),
            KekFault::AuthDenied => CredentialError::auth_denied(Some(-25293)),
            KekFault::Unavailable => {
                CredentialError::unavailable(Some(-25308), "注入的钥匙串不可用/锁定故障")
            }
            KekFault::Duplicate => {
                CredentialError::duplicate(Some(-25299), "注入的 KEK 重复条目冲突")
            }
            KekFault::AclBlocked => CredentialError::acl_blocked(Some(-25244)),
            KekFault::AmbiguousMatch => {
                CredentialError::duplicate(None, "注入的 KEK 多条歧义匹配故障")
            }
        }
    }
}

struct MemoryKekInner {
    current_owner: String,
    entries: Vec<MemoryKekEntry>,
    clock: i64,
    /// 开启后，当前构建删除其他构建创建的副本将返回 `AclBlocked`（模拟 macOS E6）。
    enforce_foreign_delete_acl: bool,
    /// 读取故障（按 owner 过滤或全局）：`None` 表示对任意 owner 生效。
    read_fault: Option<(Option<String>, KekFault)>,
    /// 仅生效一次的读取故障（用于测试单次重试/取消恢复）。
    one_shot_read_fault: Option<(Option<String>, KekFault)>,
    list_fault: Option<KekFault>,
    add_fault: Option<KekFault>,
    one_shot_add_fault: Option<KekFault>,
    delete_fault: Option<KekFault>,
    /// 记录每次 `read_copy` 被请求的 `(kek_id, owner_tag)` 顺序，便于断言不回退/只读一条。
    read_log: Vec<(KekId, String)>,
}

/// 平台无关的内存 [`KekProvider`]：支持跨构建身份切换、非本构建读取弹窗计数、歧义重复项与全套故障注入。
pub struct MemoryKekProvider {
    inner: Mutex<MemoryKekInner>,
    /// 非当前构建副本的 `read_copy` 计数（对应 macOS 升级时的真实系统授权弹窗次数）。
    prompt_count: AtomicUsize,
    own_read_count: AtomicUsize,
    list_count: AtomicUsize,
    add_count: AtomicUsize,
    delete_count: AtomicUsize,
}

impl Default for MemoryKekProvider {
    fn default() -> Self {
        Self::new("build-v1")
    }
}

impl MemoryKekProvider {
    pub fn new(initial_owner: impl Into<String>) -> Self {
        let owner = initial_owner.into();
        assert!(
            validate_owner_tag(&owner).is_ok(),
            "MemoryKekProvider owner tag must be valid: {owner:?}"
        );
        Self {
            inner: Mutex::new(MemoryKekInner {
                current_owner: owner,
                entries: Vec::new(),
                clock: 1_700_000_000,
                enforce_foreign_delete_acl: false,
                read_fault: None,
                one_shot_read_fault: None,
                list_fault: None,
                add_fault: None,
                one_shot_add_fault: None,
                delete_fault: None,
                read_log: Vec::new(),
            }),
            prompt_count: AtomicUsize::new(0),
            own_read_count: AtomicUsize::new(0),
            list_count: AtomicUsize::new(0),
            add_count: AtomicUsize::new(0),
            delete_count: AtomicUsize::new(0),
        }
    }

    /// 切换当前运行的构建身份（模拟 ad-hoc 升级到新构建或回退到上一构建）。
    pub fn set_current_owner(&self, owner: impl Into<String>) {
        let owner = owner.into();
        assert!(
            validate_owner_tag(&owner).is_ok(),
            "MemoryKekProvider owner tag must be valid: {owner:?}"
        );
        self.inner.lock().unwrap().current_owner = owner;
    }

    /// 开启/关闭跨构建删除返回 `AclBlocked`（模拟 macOS `0x200` 实测 E6）。
    pub fn set_enforce_foreign_delete_acl(&self, enabled: bool) {
        self.inner.lock().unwrap().enforce_foreign_delete_acl = enabled;
    }

    /// 设置合成时钟（用于精确控制不同副本的 `mdat` 先后顺序）。
    pub fn set_clock(&self, unix_secs: i64) {
        self.inner.lock().unwrap().clock = unix_secs;
    }

    pub fn advance_clock(&self, delta_secs: i64) {
        self.inner.lock().unwrap().clock += delta_secs;
    }

    /// 注入持久读取故障（`target_owner = Some(tag)` 时仅针对该副本触发）。
    pub fn set_read_fault(&self, target_owner: Option<&str>, fault: Option<KekFault>) {
        self.inner.lock().unwrap().read_fault =
            fault.map(|f| (target_owner.map(ToOwned::to_owned), f));
    }

    /// 注入一次性读取故障。
    pub fn set_one_shot_read_fault(&self, target_owner: Option<&str>, fault: KekFault) {
        self.inner.lock().unwrap().one_shot_read_fault =
            Some((target_owner.map(ToOwned::to_owned), fault));
    }

    pub fn set_list_fault(&self, fault: Option<KekFault>) {
        self.inner.lock().unwrap().list_fault = fault;
    }

    pub fn set_add_fault(&self, fault: Option<KekFault>) {
        self.inner.lock().unwrap().add_fault = fault;
    }

    pub fn set_one_shot_add_fault(&self, fault: KekFault) {
        self.inner.lock().unwrap().one_shot_add_fault = Some(fault);
    }

    pub fn set_delete_fault(&self, fault: Option<KekFault>) {
        self.inner.lock().unwrap().delete_fault = fault;
    }

    /// 直接以指定构建身份与 `mdat` 植入副本（测试跨版本/多副本场景用）。
    pub fn seed_copy(
        &self,
        kek_id: KekId,
        owner_tag: &str,
        key: [u8; KEK_LEN],
        modified_at: i64,
    ) {
        assert!(validate_owner_tag(owner_tag).is_ok());
        let mut inner = self.inner.lock().unwrap();
        inner.entries.push(MemoryKekEntry {
            kek_id,
            owner_tag: owner_tag.to_string(),
            key: Zeroizing::new(key),
            modified_at,
            created_by: owner_tag.to_string(),
        });
    }

    /// 故意插入两条同 `(kek_id, owner_tag)` 副本，用于测试歧义重复检测。
    pub fn insert_ambiguous_duplicate(
        &self,
        kek_id: KekId,
        owner_tag: &str,
        key_a: [u8; KEK_LEN],
        key_b: [u8; KEK_LEN],
    ) {
        assert!(validate_owner_tag(owner_tag).is_ok());
        let mut inner = self.inner.lock().unwrap();
        let ts = inner.clock;
        inner.entries.push(MemoryKekEntry {
            kek_id,
            owner_tag: owner_tag.to_string(),
            key: Zeroizing::new(key_a),
            modified_at: ts,
            created_by: owner_tag.to_string(),
        });
        inner.entries.push(MemoryKekEntry {
            kek_id,
            owner_tag: owner_tag.to_string(),
            key: Zeroizing::new(key_b),
            modified_at: ts + 1,
            created_by: owner_tag.to_string(),
        });
    }

    /// 清空全部 KEK 副本（模拟用户重置钥匙串或迁移到无钥匙串的新 Mac）。
    pub fn wipe_all_copies(&self) {
        self.inner.lock().unwrap().entries.clear();
    }

    /// 触发弹窗的跨构建读取次数（核心体验指标）。
    pub fn prompt_count(&self) -> usize {
        self.prompt_count.load(Ordering::SeqCst)
    }

    pub fn own_read_count(&self) -> usize {
        self.own_read_count.load(Ordering::SeqCst)
    }

    pub fn list_count(&self) -> usize {
        self.list_count.load(Ordering::SeqCst)
    }

    pub fn add_count(&self) -> usize {
        self.add_count.load(Ordering::SeqCst)
    }

    pub fn delete_count(&self) -> usize {
        self.delete_count.load(Ordering::SeqCst)
    }

    pub fn reset_counters(&self) {
        self.prompt_count.store(0, Ordering::SeqCst);
        self.own_read_count.store(0, Ordering::SeqCst);
        self.list_count.store(0, Ordering::SeqCst);
        self.add_count.store(0, Ordering::SeqCst);
        self.delete_count.store(0, Ordering::SeqCst);
        self.inner.lock().unwrap().read_log.clear();
    }

    pub fn read_log(&self) -> Vec<(KekId, String)> {
        self.inner.lock().unwrap().read_log.clone()
    }

    /// 返回当前为某个 `kek_id` 持有的所有副本 owner 标签（测试断言用）。
    pub fn owners_for(&self, kek_id: &KekId) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        let mut owners: Vec<String> = inner
            .entries
            .iter()
            .filter(|e| e.kek_id == *kek_id)
            .map(|e| e.owner_tag.clone())
            .collect();
        owners.sort();
        owners
    }

    /// 返回所有 `kek_id` 及其对应副本数（测试断言用）。
    pub fn copy_counts_by_kek(&self) -> HashMap<KekId, usize> {
        let inner = self.inner.lock().unwrap();
        let mut counts = HashMap::new();
        for entry in &inner.entries {
            *counts.entry(entry.kek_id).or_insert(0) += 1;
        }
        counts
    }
}

impl KekProvider for MemoryKekProvider {
    fn current_owner_tag(&self) -> Result<String, CredentialError> {
        Ok(self.inner.lock().unwrap().current_owner.clone())
    }

    fn list_copies(&self, kek_id: &KekId) -> Result<Vec<KekCopyMeta>, CredentialError> {
        self.list_count.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.lock().unwrap();
        if let Some(fault) = inner.list_fault {
            return Err(fault.into_error());
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for entry in &inner.entries {
            if entry.kek_id == *kek_id {
                if !seen.insert(entry.owner_tag.as_str()) {
                    return Err(CredentialError::duplicate(
                        None,
                        "检测到多条重复的 KEK 副本，已拒绝歧义匹配",
                    ));
                }
                out.push(KekCopyMeta {
                    kek_id: entry.kek_id,
                    owner_tag: entry.owner_tag.clone(),
                    modified_at: Some(entry.modified_at),
                });
            }
        }
        Ok(out)
    }

    fn read_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
    ) -> Result<Zeroizing<[u8; KEK_LEN]>, CredentialError> {
        validate_owner_tag(owner_tag)?;
        let mut inner = self.inner.lock().unwrap();
        inner.read_log.push((*kek_id, owner_tag.to_string()));

        let is_foreign = inner.current_owner != owner_tag;
        if is_foreign {
            self.prompt_count.fetch_add(1, Ordering::SeqCst);
        } else {
            self.own_read_count.fetch_add(1, Ordering::SeqCst);
        }

        if let Some((filter, fault)) = inner.one_shot_read_fault.as_ref() {
            let matches = filter.as_deref().is_none_or(|f| f == owner_tag);
            if matches {
                let fault = *fault;
                inner.one_shot_read_fault = None;
                return Err(fault.into_error());
            }
        }
        if let Some((filter, fault)) = inner.read_fault.as_ref() {
            if filter.as_deref().is_none_or(|f| f == owner_tag) {
                return Err(fault.into_error());
            }
        }

        let matches: Vec<&MemoryKekEntry> = inner
            .entries
            .iter()
            .filter(|e| e.kek_id == *kek_id && e.owner_tag == owner_tag)
            .collect();
        match matches.as_slice() {
            [] => Err(CredentialError::not_found(
                Some(-25300),
                "未找到对应 KEK 副本",
            )),
            [only] => Ok(only.key.clone()),
            _ => Err(CredentialError::duplicate(
                None,
                "存在多条歧义 KEK 匹配，已拒绝读取",
            )),
        }
    }

    fn add_copy(
        &self,
        kek_id: &KekId,
        owner_tag: &str,
        key: &[u8; KEK_LEN],
    ) -> Result<(), CredentialError> {
        validate_owner_tag(owner_tag)?;
        self.add_count.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.inner.lock().unwrap();
        if let Some(fault) = inner.one_shot_add_fault.take() {
            return Err(fault.into_error());
        }
        if let Some(fault) = inner.add_fault {
            return Err(fault.into_error());
        }
        // 严格 add-only：重复 (kek_id, owner_tag) 必须返回 Duplicate，绝不覆写既有密钥。
        if inner
            .entries
            .iter()
            .any(|e| e.kek_id == *kek_id && e.owner_tag == owner_tag)
        {
            return Err(CredentialError::duplicate(
                Some(-25299),
                "KEK 副本已存在，add-only 模式拒绝覆写",
            ));
        }
        inner.clock += 1;
        let ts = inner.clock;
        let created_by = inner.current_owner.clone();
        inner.entries.push(MemoryKekEntry {
            kek_id: *kek_id,
            owner_tag: owner_tag.to_string(),
            key: Zeroizing::new(*key),
            modified_at: ts,
            created_by,
        });
        Ok(())
    }

    fn delete_copy(&self, kek_id: &KekId, owner_tag: &str) -> Result<(), CredentialError> {
        validate_owner_tag(owner_tag)?;
        self.delete_count.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.inner.lock().unwrap();
        if let Some(fault) = inner.delete_fault {
            return Err(fault.into_error());
        }
        let matching_indices: Vec<usize> = inner
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.kek_id == *kek_id && e.owner_tag == owner_tag).then_some(i))
            .collect();
        match matching_indices.as_slice() {
            [] => Err(CredentialError::not_found(
                Some(-25300),
                "未找到待删除的 KEK 副本",
            )),
            [idx] => {
                if inner.enforce_foreign_delete_acl
                    && inner.entries[*idx].created_by != inner.current_owner
                {
                    return Err(CredentialError::acl_blocked(Some(-25244)));
                }
                inner.entries.remove(*idx);
                Ok(())
            }
            _ => Err(CredentialError::duplicate(
                None,
                "存在多条歧义 KEK 匹配，已拒绝删除",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kek_id_and_account_attr_roundtrip_strictly() {
        let id = KekId::from_bytes([
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ]);
        assert_eq!(id.to_hex(), "0123456789abcdeffedcba9876543210");
        assert_eq!(KekId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(KekId::from_hex("0123456789ABCDEFFEDCBA9876543210"), None);
        assert_eq!(KekId::from_hex("short"), None);

        let attr = format_kek_account(&id, "deadbeef01234567").unwrap();
        assert_eq!(
            parse_kek_account(&attr),
            Some((id, "deadbeef01234567".to_string()))
        );
        assert_eq!(parse_kek_account("not-a-kek/owner"), None);
        assert_eq!(parse_kek_account(&format!("{}/a/b", id.to_hex())), None);
        assert_eq!(parse_kek_account(&format!("{}/", id.to_hex())), None);
        assert!(format_kek_account(&id, "bad/owner").is_err());
        assert!(format_kek_account(&id, "").is_err());
    }

    #[test]
    fn kek_os_status_mapping_covers_all_required_codes() {
        assert_eq!(
            map_kek_os_status_code(-128),
            CredentialErrorKind::UserCanceled
        );
        assert_eq!(
            map_kek_os_status_code(-25293),
            CredentialErrorKind::AuthDenied
        );
        assert_eq!(
            map_kek_os_status_code(-25244),
            CredentialErrorKind::AclBlocked
        );
        assert_eq!(map_kek_os_status_code(-25300), CredentialErrorKind::NotFound);
        assert_eq!(
            map_kek_os_status_code(-25299),
            CredentialErrorKind::Duplicate
        );
        assert_eq!(
            map_kek_os_status_code(-25308),
            CredentialErrorKind::Unavailable
        );
        assert_eq!(
            map_kek_os_status_code(-25291),
            CredentialErrorKind::Unavailable
        );
        assert_eq!(map_kek_os_status_code(-50), CredentialErrorKind::Os);
    }

    #[test]
    fn memory_kek_provider_enforces_add_only_ambiguity_and_fault_hooks() {
        let provider = MemoryKekProvider::new("build-v1");
        let id = KekId::generate().unwrap();
        let key1 = [0x11u8; KEK_LEN];
        let key2 = [0x22u8; KEK_LEN];

        assert!(provider.list_copies(&id).unwrap().is_empty());
        provider.add_copy(&id, "build-v1", &key1).unwrap();

        // Add-only: duplicate add fails with Duplicate and preserves original key intact.
        let dup = provider.add_copy(&id, "build-v1", &key2).unwrap_err();
        assert_eq!(dup.kind(), CredentialErrorKind::Duplicate);
        assert_eq!(*provider.read_copy(&id, "build-v1").unwrap(), key1);
        assert_eq!(provider.prompt_count(), 0);
        assert_eq!(provider.own_read_count(), 1);

        // Foreign read increments prompt counter; foreign delete with E6 ACL returns AclBlocked.
        provider.set_current_owner("build-v2");
        provider.set_enforce_foreign_delete_acl(true);
        assert_eq!(*provider.read_copy(&id, "build-v1").unwrap(), key1);
        assert_eq!(provider.prompt_count(), 1);
        let acl_err = provider.delete_copy(&id, "build-v1").unwrap_err();
        assert_eq!(acl_err.kind(), CredentialErrorKind::AclBlocked);

        // Injectable faults cover every required error classification.
        for (fault, expected) in [
            (KekFault::UserCanceled, CredentialErrorKind::UserCanceled),
            (KekFault::AuthDenied, CredentialErrorKind::AuthDenied),
            (KekFault::Unavailable, CredentialErrorKind::Unavailable),
            (KekFault::Duplicate, CredentialErrorKind::Duplicate),
            (KekFault::AclBlocked, CredentialErrorKind::AclBlocked),
            (KekFault::AmbiguousMatch, CredentialErrorKind::Duplicate),
        ] {
            provider.set_read_fault(None, Some(fault));
            assert_eq!(
                provider.read_copy(&id, "build-v1").unwrap_err().kind(),
                expected
            );
        }
        provider.set_read_fault(None, None);

        // True ambiguous duplicates are rejected on list, read, and delete.
        let id_dup = KekId::generate().unwrap();
        provider.insert_ambiguous_duplicate(id_dup, "build-v2", key1, key2);
        assert_eq!(
            provider.list_copies(&id_dup).unwrap_err().kind(),
            CredentialErrorKind::Duplicate
        );
        assert_eq!(
            provider.read_copy(&id_dup, "build-v2").unwrap_err().kind(),
            CredentialErrorKind::Duplicate
        );
        assert_eq!(
            provider.delete_copy(&id_dup, "build-v2").unwrap_err().kind(),
            CredentialErrorKind::Duplicate
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_current_owner_tag_is_deterministic_16_hex() {
        let provider = MacosKekProvider::new();
        assert_eq!(provider.service(), maild_brand::VAULT_KEY_SERVICE);
        let tag_a = provider.current_owner_tag().unwrap();
        let tag_b = provider.current_owner_tag().unwrap();
        assert_eq!(tag_a, tag_b);
        assert_eq!(tag_a.len(), OWNER_TAG_HEX_LEN);
        assert!(tag_a
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    /// 隔离临时 `HOME` 分区钥匙串（0x200）集成测试：绝不触碰当前用户的真实 `login.keychain-db`。
    /// 手动运行：`cargo test -p maild --lib credential_kek::tests::macos_isolated_partitioned_keychain_kek_roundtrip -- --ignored --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "spawns an isolated temp-HOME macOS partitioned keychain via `security` CLI"]
    fn macos_isolated_partitioned_keychain_kek_roundtrip() {
        use std::process::Command;

        let temp_home = tempfile::tempdir().unwrap();
        let keychains_dir = temp_home.path().join("Library").join("Keychains");
        let prefs_dir = temp_home.path().join("Library").join("Preferences");
        std::fs::create_dir_all(&keychains_dir).unwrap();
        // 必须先创建 Library/Preferences，否则 `security default-keychain` 无法写入 HOME 下的
        // com.apple.security.plist，子进程 SecKeychainCopyDefault 会返回 -25307。
        std::fs::create_dir_all(&prefs_dir).unwrap();
        // 避免命名为 login.keychain（macOS 27 securityd 对 login.keychain* 走 dp_login 特判）。
        let kc_path = keychains_dir.join("vault-test.keychain-db");
        let kc_pass = "isolated-vault-test-pass";

        let run_security = |args: &[&str]| {
            let output = Command::new("/usr/bin/security")
                .args(args)
                .env("HOME", temp_home.path())
                .output()
                .expect("run /usr/bin/security");
            assert!(
                output.status.success(),
                "security {:?} failed: stdout={} stderr={}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        let kc_str = kc_path.to_str().unwrap();
        run_security(&["create-keychain", "-p", kc_pass, kc_str]);
        run_security(&["default-keychain", "-d", "user", "-s", kc_str]);
        run_security(&["list-keychains", "-d", "user", "-s", kc_str]);
        run_security(&["unlock-keychain", "-p", kc_pass, kc_str]);

        // Re-invoke this test binary in a clean child process whose HOME points strictly to temp_home.
        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .args([
                "--exact",
                "credential_kek::tests::macos_isolated_partitioned_keychain_subprocess_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", temp_home.path())
            .env("MAILD_ISOLATED_KEK_SUBPROCESS", "1")
            .output()
            .expect("spawn isolated KEK child process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated KEK child failed or ran 0 tests:\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "internal child helper for macos_isolated_partitioned_keychain_kek_roundtrip"]
    fn macos_isolated_partitioned_keychain_subprocess_helper() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::account_catalog::{generate_account_id, CredentialKey, CredentialRole};
        use crate::credential::CredentialStore as _;
        use crate::credential_vault::{parse_vault_header, VaultPresence, VaultStore};

        // Guard so direct `--ignored` runs NEVER touch the real user login keychain.
        if std::env::var_os("MAILD_ISOLATED_KEK_SUBPROCESS").is_none() {
            return;
        }
        let provider = MacosKekProvider::new();
        let owner = provider.current_owner_tag().unwrap();
        let kek_id = KekId::generate().unwrap();
        let key_a = [0x5Au8; KEK_LEN];
        let key_b = [0xA5u8; KEK_LEN];

        // 1. Direct MacosKekProvider FFI roundtrip on isolated vault-test.keychain-db.
        assert!(provider.list_copies(&kek_id).unwrap().is_empty());
        provider.add_copy(&kek_id, &owner, &key_a).unwrap();

        // Add-only collision must return Duplicate (-25299) and keep key_a untouched.
        let dup = provider.add_copy(&kek_id, &owner, &key_b).unwrap_err();
        assert_eq!(dup.kind(), CredentialErrorKind::Duplicate);
        assert_eq!(dup.status, Some(ERR_SEC_DUPLICATE_ITEM));

        let copies = provider.list_copies(&kek_id).unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].owner_tag, owner);
        assert!(copies[0].modified_at.is_some_and(|ts| ts > 0));

        let loaded = provider.read_copy(&kek_id, &owner).unwrap();
        assert_eq!(*loaded, key_a);

        // Multi-item CFArray path: a second owner copy + an unrelated kek_id in the same service.
        let other_kek_id = KekId::generate().unwrap();
        provider.add_copy(&kek_id, "peer-owner-v2", &key_a).unwrap();
        provider.add_copy(&other_kek_id, &owner, &key_b).unwrap();
        let multi_copies = provider.list_copies(&kek_id).unwrap();
        assert_eq!(multi_copies.len(), 2);
        assert!(multi_copies.iter().all(|c| c.kek_id == kek_id && c.modified_at.is_some_and(|ts| ts > 0)));
        assert_eq!(*provider.read_copy(&kek_id, "peer-owner-v2").unwrap(), key_a);
        assert_eq!(*provider.read_copy(&other_kek_id, &owner).unwrap(), key_b);
        provider.delete_copy(&kek_id, "peer-owner-v2").unwrap();
        provider.delete_copy(&other_kek_id, &owner).unwrap();

        provider.delete_copy(&kek_id, &owner).unwrap();
        let delete_again = provider.delete_copy(&kek_id, &owner).unwrap_err();
        assert_eq!(delete_again.kind(), CredentialErrorKind::NotFound);
        assert_eq!(delete_again.status, Some(ERR_SEC_ITEM_NOT_FOUND));
        let missing = provider.read_copy(&kek_id, &owner).unwrap_err();
        assert_eq!(missing.kind(), CredentialErrorKind::NotFound);
        assert_eq!(missing.status, Some(ERR_SEC_ITEM_NOT_FOUND));
        assert!(provider.list_copies(&kek_id).unwrap().is_empty());

        // 2. VaultStore<MacosKekProvider> create / reopen / rotate / lock / unlock roundtrip.
        let temp_home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let vault_dir = temp_home.join("vault-state");
        std::fs::create_dir(&vault_dir).unwrap();
        std::fs::set_permissions(&vault_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let vault_path = vault_dir.join("credentials.vault");

        let k_imap = CredentialKey::new(generate_account_id(), CredentialRole::Incoming, 1);
        let k_oauth = CredentialKey::new(generate_account_id(), CredentialRole::OAuthRefresh, 1);

        let store1 = VaultStore::new(vault_path.clone(), MacosKekProvider::new());
        store1.save(&k_imap, b"imap-secret-v1").unwrap();
        store1.save(&k_oauth, b"oauth-rt-v1").unwrap();

        let meta = std::fs::metadata(&vault_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let vault_bytes = std::fs::read(&vault_path).unwrap();
        let header = parse_vault_header(&vault_bytes).unwrap();
        let vault_copies = provider.list_copies(&header.kek_id).unwrap();
        assert_eq!(vault_copies.len(), 1);
        assert_eq!(vault_copies[0].owner_tag, owner);

        // Lock session -> zero-prompt presence is Unknown; unlock via load -> Saved.
        store1.lock_session();
        assert!(!store1.is_unlocked());
        assert_eq!(store1.presence(&k_imap).unwrap(), VaultPresence::Unknown);
        assert_eq!(store1.load(&k_imap).unwrap().expose(), b"imap-secret-v1");
        assert!(store1.is_unlocked());
        assert_eq!(store1.presence(&k_imap).unwrap(), VaultPresence::Saved);

        // Rotate credential in-place inside vault.
        store1
            .update_existing(&k_oauth, b"oauth-rt-v2-rotated")
            .unwrap();
        assert_eq!(
            store1.load(&k_oauth).unwrap().expose(),
            b"oauth-rt-v2-rotated"
        );

        // Reopen with a brand-new VaultStore instance (simulating process restart).
        let store2 = VaultStore::new(vault_path, MacosKekProvider::new());
        assert!(!store2.is_unlocked());
        assert_eq!(store2.presence(&k_imap).unwrap(), VaultPresence::Unknown);
        assert!(!store2.list_attrs_with_completeness().unwrap().complete);

        assert_eq!(store2.load(&k_imap).unwrap().expose(), b"imap-secret-v1");
        assert_eq!(
            store2.load(&k_oauth).unwrap().expose(),
            b"oauth-rt-v2-rotated"
        );
        let listing = store2.list_attrs_with_completeness().unwrap();
        assert!(listing.complete);
        assert_eq!(listing.attrs.len(), 2);

        assert!(store2.delete(&k_imap).unwrap());
        assert_eq!(store2.presence(&k_imap).unwrap(), VaultPresence::Missing);
        assert_eq!(
            store2.load(&k_imap).unwrap_err().kind(),
            CredentialErrorKind::NotFound
        );

        // Clean up the vault KEK copy inside the isolated keychain and verify removal.
        provider.delete_copy(&header.kek_id, &owner).unwrap();
        assert!(provider.list_copies(&header.kek_id).unwrap().is_empty());
    }
}
