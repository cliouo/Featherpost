//! Pure Rust state machine, view-model builder, text sanitization, and redacted OTP wrapper
//! for the in-process macOS menu bar host (`featherpost-agent`, ADR-0051 M2).
//!
//! Kept 100% free of AppKit / platform dependencies so every formatting, redaction,
//! expiry, sanitization, monotonic-revision, and submenu-gating invariant is directly
//! unit-tested on every platform.

use maild_client::MenuSnapshot;
use maild_l10n::Locale;
use zeroize::Zeroizing;

/// Character limits for single-line menu item labels (counted in Unicode scalar values).
const MAX_OTP_SOURCE_CHARS: usize = 24;
const MAX_SENDER_CHARS: usize = 22;
const MAX_SUBJECT_CHARS: usize = 36;
const MAX_ACCOUNT_CHARS: usize = 24;

/// Ephemeral OTP string that never prints in `Debug` and zeroizes its heap buffer on drop.
#[derive(Eq, PartialEq)]
pub struct SecretCode(Zeroizing<String>);

impl SecretCode {
    pub fn new(code: String) -> Self {
        Self(Zeroizing::new(code))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for SecretCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretCode([REDACTED])")
    }
}

/// Resolve UI locale from daemon effective locales, falling back to OS preferred languages.
pub fn resolve_locale(
    effective: Option<&[String]>,
    system: impl FnOnce() -> Vec<String>,
) -> Locale {
    match effective {
        Some(effective) if !effective.is_empty() => maild_l10n::negotiate(effective),
        _ => maild_l10n::negotiate(&system()),
    }
}

/// Normalize folder name for actions; empty folders default to `"INBOX"`.
pub fn normalize_folder(folder: &str) -> String {
    let trimmed = folder.trim();
    if trimmed.is_empty() {
        "INBOX".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns true if `c` is a Unicode bidirectional override/isolate/directional mark
/// that could spoof displayed text order in a menu item.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitize untrusted mail metadata into a clean single-line string:
/// - collapses `\r`, `\n`, `\t` and whitespace into single ASCII spaces
/// - strips ASCII/Unicode control characters and Unicode Bidi formatting characters
/// - trims leading/trailing whitespace
pub fn sanitize_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;

    for ch in input.chars() {
        if matches!(ch, '\r' | '\n' | '\t') || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() || is_bidi_control(ch) {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }

    out
}

/// Truncate a string safely by Unicode scalar count (never slices mid-UTF-8).
pub fn truncate_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = input.chars().count();
    if count <= max_chars {
        return input.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let prefix: String = input.chars().take(max_chars - 1).collect();
    let trimmed = prefix.trim_end();
    format!("{trimmed}…")
}

/// Sanitize and truncate untrusted mail text for menu display.
pub fn sanitize_and_truncate(input: &str, max_chars: usize) -> String {
    let cleaned = sanitize_inline(input);
    truncate_chars(&cleaned, max_chars)
}

/// Format status bar unread badge text (`0` -> `None`, `1..=99` -> exact, `>=100` -> `"99+"`).
pub fn format_badge(unread_count: u64, ready: bool) -> Option<String> {
    if !ready || unread_count == 0 {
        return None;
    }
    if unread_count >= 100 {
        Some("99+".to_string())
    } else {
        Some(unread_count.to_string())
    }
}

/// Main-thread cached menu state backed directly by in-process `MenuSummaryHub` snapshots.
/// Zero optimistic mutation or rollback state; enforces monotonic `rev` ordering.
#[derive(Clone, Debug)]
pub struct InProcessMenuState {
    snapshot: Option<MenuSnapshot>,
    locale: Locale,
    last_rev: u64,
}

impl InProcessMenuState {
    pub fn new(initial_locale: Locale) -> Self {
        Self {
            snapshot: None,
            locale: initial_locale,
            last_rev: 0,
        }
    }

    pub fn locale(&self) -> Locale {
        self.locale
    }

    #[cfg(test)]
    pub fn last_rev(&self) -> u64 {
        self.last_rev
    }

    /// Apply a snapshot if its `rev` is strictly newer than the last applied snapshot
    /// (or if no snapshot has been applied yet). Returns `true` if applied.
    pub fn apply_snapshot(
        &mut self,
        snapshot: MenuSnapshot,
        system_languages: impl FnOnce() -> Vec<String>,
    ) -> bool {
        if self.snapshot.is_some() && snapshot.rev <= self.last_rev {
            return false;
        }
        self.last_rev = snapshot.rev;
        self.locale = resolve_locale(Some(&snapshot.effective_locales), system_languages);
        self.snapshot = Some(snapshot);
        true
    }

    pub fn apply_locale(
        &mut self,
        effective: &[String],
        system_languages: impl FnOnce() -> Vec<String>,
    ) {
        self.locale = resolve_locale(Some(effective), system_languages);
    }

    pub fn badge_text(&self) -> Option<String> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| format_badge(snapshot.unread_count, true))
    }

    pub fn tooltip(&self, product: &str) -> String {
        match &self.snapshot {
            Some(snapshot) => {
                (self.locale.messages().menu.badge_tooltip)(product, snapshot.unread_count)
            }
            None => product.to_string(),
        }
    }

    /// Build the dynamic top portion of the `NSMenu` in 0ms from cached state and `now_unix_secs`.
    pub fn build_menu_model(&self, now_unix_secs: u64) -> MenuViewModel {
        let m = &self.locale.messages().menu;

        let Some(snapshot) = self.snapshot.as_ref() else {
            return MenuViewModel {
                pinned_otp: None,
                section: MenuTopSection::Loading {
                    label: m.status_reconnecting.to_string(),
                },
            };
        };

        // 5-minute OTP freshness check on the spot during `menuNeedsUpdate:` (zero timers).
        let pinned_otp = snapshot.recent_otp.as_ref().and_then(|otp| {
            if now_unix_secs >= otp.expires_at {
                return None;
            }
            let title = if snapshot.show_sensitive {
                let source_raw = if !otp.sender_label.is_empty() {
                    otp.sender_label.as_str()
                } else {
                    otp.account_label.as_str()
                };
                let source = sanitize_and_truncate(source_raw, MAX_OTP_SOURCE_CHARS);
                let age = (m.relative_time)(now_unix_secs.saturating_sub(otp.detected_at));
                (m.copy_recent_otp)(&source, &age)
            } else {
                let account = non_empty_sanitized(&otp.account_label, MAX_ACCOUNT_CHARS);
                (m.copy_recent_otp_masked)(account.as_deref())
            };
            Some(PinnedOtpItem {
                title,
                action: MenuAction::CopyOtp {
                    account: otp.account.clone(),
                    folder: normalize_folder(&otp.folder),
                    uid: otp.uid.clone(),
                },
            })
        });

        let unread_items: Vec<UnreadMenuItem> = snapshot
            .messages
            .iter()
            .map(|msg| {
                let age = (m.relative_time)(now_unix_secs.saturating_sub(msg.sort_at));
                let title = if snapshot.show_sensitive {
                    let sender_raw = if !msg.sender_label.is_empty() {
                        msg.sender_label.as_str()
                    } else {
                        msg.account_label.as_str()
                    };
                    let sender = sanitize_and_truncate(sender_raw, MAX_SENDER_CHARS);
                    let subject_clean = sanitize_and_truncate(&msg.subject, MAX_SUBJECT_CHARS);
                    let subject = if subject_clean.is_empty() {
                        m.no_subject.to_string()
                    } else {
                        subject_clean
                    };
                    if sender.is_empty() {
                        format!("{subject} · {age}")
                    } else {
                        format!("{sender} · {subject} · {age}")
                    }
                } else {
                    let account = non_empty_sanitized(&msg.account_label, MAX_ACCOUNT_CHARS);
                    (m.masked_unread_item)(account.as_deref(), &age)
                };

                let folder = normalize_folder(&msg.folder);
                let mut submenu = Vec::with_capacity(4);
                submenu.push(SubmenuEntry {
                    title: m.action_open_in_window.to_string(),
                    action: MenuAction::OpenMessage {
                        account: msg.account.clone(),
                        folder: folder.clone(),
                        uid: msg.uid.clone(),
                    },
                });
                submenu.push(SubmenuEntry {
                    title: m.action_mark_read.to_string(),
                    action: MenuAction::MarkRead {
                        account: msg.account.clone(),
                        folder: folder.clone(),
                        uid: msg.uid.clone(),
                    },
                });
                if msg.has_archive_folder {
                    if let Some(archive_folder) =
                        msg.archive_folder.as_deref().filter(|s| !s.is_empty())
                    {
                        submenu.push(SubmenuEntry {
                            title: m.action_archive.to_string(),
                            action: MenuAction::Archive {
                                account: msg.account.clone(),
                                folder: folder.clone(),
                                uid: msg.uid.clone(),
                                archive_folder: archive_folder.to_string(),
                            },
                        });
                    }
                }
                if msg.has_otp {
                    submenu.push(SubmenuEntry {
                        title: m.action_copy_otp.to_string(),
                        action: MenuAction::CopyOtp {
                            account: msg.account.clone(),
                            folder,
                            uid: msg.uid.clone(),
                        },
                    });
                }

                UnreadMenuItem { title, submenu }
            })
            .collect();

        let empty_label = unread_items.is_empty().then(|| m.no_unread.to_string());
        MenuViewModel {
            pinned_otp,
            section: MenuTopSection::Online {
                header: m.unread_section_header.to_string(),
                unread_items,
                empty_label,
            },
        }
    }
}

fn non_empty_sanitized(input: &str, max_chars: usize) -> Option<String> {
    let cleaned = sanitize_and_truncate(input, max_chars);
    (!cleaned.is_empty()).then_some(cleaned)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MenuAction {
    OpenMessage {
        account: String,
        folder: String,
        uid: String,
    },
    MarkRead {
        account: String,
        folder: String,
        uid: String,
    },
    Archive {
        account: String,
        folder: String,
        uid: String,
        archive_folder: String,
    },
    CopyOtp {
        account: String,
        folder: String,
        uid: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedOtpItem {
    pub title: String,
    pub action: MenuAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmenuEntry {
    pub title: String,
    pub action: MenuAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreadMenuItem {
    pub title: String,
    pub submenu: Vec<SubmenuEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MenuTopSection {
    Online {
        header: String,
        unread_items: Vec<UnreadMenuItem>,
        empty_label: Option<String>,
    },
    Loading {
        label: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MenuViewModel {
    pub pinned_otp: Option<PinnedOtpItem>,
    pub section: MenuTopSection,
}

#[cfg(test)]
mod tests {
    use super::*;
    use maild_client::{MenuMessageItem, MenuOtpPointerSummary};

    fn sample_snapshot(now: u64, rev: u64, show_sensitive: bool) -> MenuSnapshot {
        MenuSnapshot {
            unread_count: 3,
            show_sensitive,
            effective_locales: vec!["en-US".into()],
            recent_otp: Some(MenuOtpPointerSummary {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "101".into(),
                sender_label: if show_sensitive {
                    "GitHub".into()
                } else {
                    String::new()
                },
                account_label: "work".into(),
                detected_at: now - 30,
                expires_at: now + 270,
            }),
            messages: vec![
                MenuMessageItem {
                    account: "work".into(),
                    account_label: "work".into(),
                    folder: "".into(),
                    uid: "101".into(),
                    sender_label: if show_sensitive {
                        "GitHub".into()
                    } else {
                        String::new()
                    },
                    subject: if show_sensitive {
                        "Your login code".into()
                    } else {
                        String::new()
                    },
                    sort_at: now - 30,
                    has_archive_folder: true,
                    archive_folder: Some("Archive".into()),
                    has_otp: true,
                },
                MenuMessageItem {
                    account: "personal".into(),
                    account_label: "personal".into(),
                    folder: "INBOX".into(),
                    uid: "102".into(),
                    sender_label: if show_sensitive {
                        "Alice".into()
                    } else {
                        String::new()
                    },
                    subject: if show_sensitive {
                        "Dinner tonight?".into()
                    } else {
                        String::new()
                    },
                    sort_at: now - 180,
                    has_archive_folder: false,
                    archive_folder: None,
                    has_otp: false,
                },
            ],
            rev,
        }
    }

    #[test]
    fn secret_code_redacts_debug() {
        let secret = SecretCode::new("918273".into());
        assert_eq!(secret.as_str(), "918273");
        let debug = format!("{secret:?}");
        assert_eq!(debug, "SecretCode([REDACTED])");
        assert!(!debug.contains("918273"));
    }

    #[test]
    fn locale_resolution_prefers_daemon_effective_and_falls_back_to_os() {
        let english_os = || vec!["en-US".to_string()];
        let chinese = ["zh-Hans-CN".to_string(), "en".to_string()];
        assert_eq!(resolve_locale(Some(&chinese), english_os), Locale::ZhHans);
        assert_eq!(
            resolve_locale(Some(&["en".to_string()]), || panic!("daemon answered")),
            Locale::En
        );
        assert_eq!(resolve_locale(None, english_os), Locale::En);
        assert_eq!(resolve_locale(Some(&[]), english_os), Locale::En);
        assert_eq!(resolve_locale(None, Vec::new), Locale::ZhHans);
    }

    #[test]
    fn monotonic_rev_drops_stale_snapshots() {
        let now = 1_700_000_000;
        let mut state = InProcessMenuState::new(Locale::ZhHans);
        assert!(state.apply_snapshot(sample_snapshot(now, 5, true), Vec::new));
        assert_eq!(state.last_rev(), 5);
        assert!(!state.apply_snapshot(sample_snapshot(now, 4, true), Vec::new));
        assert!(!state.apply_snapshot(sample_snapshot(now, 5, true), Vec::new));
        assert!(state.apply_snapshot(sample_snapshot(now, 6, true), Vec::new));
        assert_eq!(state.last_rev(), 6);
    }

    #[test]
    fn sanitization_otp_expiry_redaction_and_submenu_gating_match_adr0051() {
        let dirty = "Alice\r\n\t\x07\u{202E}Spoof\u{202C}\u{2066}Iso\u{2069}\u{200F}\u{061C}  Bob";
        assert_eq!(sanitize_inline(dirty), "Alice SpoofIso Bob");
        assert_eq!(
            sanitize_and_truncate("这是一段非常非常长的中文邮件主题用来测试截断逻辑", 10),
            "这是一段非常非常长…"
        );
        assert_eq!(truncate_chars("你好世界", 4), "你好世界");
        assert_eq!(truncate_chars("你好世界", 0), "");
        assert_eq!(truncate_chars("你好世界", 1), "…");

        let now = 1_700_000_000;
        let mut state = InProcessMenuState::new(Locale::ZhHans);
        state.apply_snapshot(sample_snapshot(now, 1, true), Vec::new);
        assert_eq!(state.badge_text(), Some("3".into()));
        assert_eq!(state.tooltip("Featherpost"), "Featherpost — 3 unread");
        assert_eq!(format_badge(100, true), Some("99+".into()));
        assert_eq!(format_badge(0, true), None);
        assert_eq!(format_badge(5, false), None);

        let before = state.build_menu_model(now + 269);
        let otp = before.pinned_otp.expect("OTP should be active");
        assert_eq!(otp.title, "Copy Recent Code (GitHub · 4m ago)");
        let expired = state.build_menu_model(now + 270);
        assert!(expired.pinned_otp.is_none());

        let MenuTopSection::Online { unread_items, .. } = before.section else {
            panic!("expected online section");
        };
        assert_eq!(unread_items[0].submenu.len(), 4);
        assert_eq!(unread_items[1].submenu.len(), 2);

        let mut masked = sample_snapshot(now, 2, false);
        masked.effective_locales = vec!["zh-Hans".into()];
        masked.recent_otp.as_mut().unwrap().sender_label = "LeakBank".into();
        masked.messages[0].sender_label = "LeakSender".into();
        masked.messages[0].subject = "LeakSubject".into();
        state.apply_snapshot(masked, Vec::new);
        let masked_model = state.build_menu_model(now);
        let masked_otp = masked_model.pinned_otp.expect("masked OTP shown");
        assert!(!masked_otp.title.contains("LeakBank"));
        let MenuTopSection::Online { unread_items, .. } = masked_model.section else {
            panic!("expected online section");
        };
        assert!(!unread_items[0].title.contains("LeakSender"));
        assert!(!unread_items[0].title.contains("LeakSubject"));
    }

    #[test]
    fn empty_unread_list_shows_no_unread_label() {
        let now = 1_700_000_000;
        let mut state = InProcessMenuState::new(Locale::En);
        state.apply_snapshot(
            MenuSnapshot {
                unread_count: 0,
                show_sensitive: true,
                effective_locales: vec!["en".into()],
                recent_otp: None,
                messages: Vec::new(),
                rev: 2,
            },
            Vec::new,
        );
        assert_eq!(state.badge_text(), None);
        assert_eq!(
            state.tooltip("Featherpost"),
            "Featherpost — No unread messages"
        );
        let model = state.build_menu_model(now);
        assert!(model.pinned_otp.is_none());
        assert_eq!(
            model.section,
            MenuTopSection::Online {
                header: "Recent Unread".into(),
                unread_items: Vec::new(),
                empty_label: Some("No Unread Messages".into()),
            }
        );
    }
}
