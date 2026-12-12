//! Pure Rust state machine, view-model builder, text sanitization, and backoff logic
//! for the menu bar companion (`maild-menu`).
//!
//! Kept 100% free of AppKit / platform dependencies so every formatting, redaction,
//! expiry, sanitization, and submenu-gating invariant is directly unit-tested.

use std::time::Duration;

use maild_client::MenuSnapshot;
use maild_l10n::Locale;

use crate::locale::resolve;

/// Bounded exponential reconnect backoff schedule (milliseconds).
pub(crate) const BACKOFF_STEPS_MS: &[u64] = &[250, 500, 1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
/// Maximum cap for reconnect delay (inclusive of jitter).
pub(crate) const MAX_BACKOFF_MS: u64 = 30_000;

/// Character limits for single-line menu item labels (counted in Unicode scalar values).
const MAX_OTP_SOURCE_CHARS: usize = 24;
const MAX_SENDER_CHARS: usize = 22;
const MAX_SUBJECT_CHARS: usize = 36;
const MAX_ACCOUNT_CHARS: usize = 24;

/// Normalize folder name for RPCs (`openFrontend`, `markMessages`, `moveMessages`, `getMenuOtpCode`).
/// Empty folders default to `"INBOX"` so every `OpenIntent::Message` carries a non-empty folder.
pub(crate) fn normalize_folder(folder: &str) -> String {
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
/// - collapses `\r`, `\n`, `\t` into single ASCII spaces
/// - strips ASCII/Unicode control characters and Unicode Bidi formatting characters
/// - collapses consecutive whitespace and trims leading/trailing spaces
pub(crate) fn sanitize_inline(input: &str) -> String {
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
/// Appends `'…'` when truncated.
pub(crate) fn truncate_chars(input: &str, max_chars: usize) -> String {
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
pub(crate) fn sanitize_and_truncate(input: &str, max_chars: usize) -> String {
    let cleaned = sanitize_inline(input);
    truncate_chars(&cleaned, max_chars)
}

/// Format status bar unread badge text:
/// - offline or `0`: `None` (clean icon only, `NSCellImagePosition::ImageOnly`)
/// - `1..=99`: exact decimal count
/// - `>= 100`: `"99+"`
pub(crate) fn format_badge(unread_count: u64, online: bool) -> Option<String> {
    if !online || unread_count == 0 {
        return None;
    }
    if unread_count >= 100 {
        Some("99+".to_string())
    } else {
        Some(unread_count.to_string())
    }
}

/// Base exponential backoff duration before jitter (250ms → 500ms → 1s → 2s → 4s → 8s → 15s → 30s).
pub(crate) fn backoff_base(attempt: u32) -> Duration {
    let idx = (attempt as usize).min(BACKOFF_STEPS_MS.len() - 1);
    Duration::from_millis(BACKOFF_STEPS_MS[idx])
}

/// Bounded exponential backoff with small deterministic jitter (`-10%..=+10%`, capped at 30s).
pub(crate) fn backoff_delay(attempt: u32, jitter_seed: u64) -> Duration {
    let base_ms = backoff_base(attempt).as_millis() as u64;
    // Map seed to percentage in [90..=110] so jitter is bounded within ±10%.
    let pct = 90 + (jitter_seed % 21);
    let jittered = (base_ms.saturating_mul(pct) / 100).clamp(1, MAX_BACKOFF_MS);
    Duration::from_millis(jittered)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionMode {
    /// Initial state before the first `menuSubscribe` response arrives.
    Connecting,
    /// Connected to `maild` and receiving live `menu/snapshot` pushes.
    Online,
    /// Lost connection; waiting in exponential backoff to reconnect.
    Reconnecting,
    /// Legacy daemon returned `-32601 METHOD_NOT_FOUND` on `menuSubscribe`; fall back to v0.5 static menu.
    LegacyStatic,
}

/// Main-thread cached menu state. Server pushes (`menu/snapshot` & `preferences/locale`)
/// are the sole source of truth — zero optimistic mutation or rollback state.
#[derive(Clone, Debug)]
pub(crate) struct MenuState {
    mode: ConnectionMode,
    snapshot: Option<MenuSnapshot>,
    locale: Locale,
}

impl MenuState {
    pub(crate) fn new(initial_locale: Locale) -> Self {
        Self {
            mode: ConnectionMode::Connecting,
            snapshot: None,
            locale: initial_locale,
        }
    }

    #[cfg(test)]
    pub(crate) fn mode(&self) -> ConnectionMode {
        self.mode
    }

    pub(crate) fn locale(&self) -> Locale {
        self.locale
    }

    pub(crate) fn apply_snapshot(
        &mut self,
        snapshot: MenuSnapshot,
        system_languages: impl FnOnce() -> Vec<String>,
    ) {
        self.mode = ConnectionMode::Online;
        self.locale = resolve(Some(&snapshot.effective_locales), system_languages);
        self.snapshot = Some(snapshot);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn apply_locale(
        &mut self,
        effective: &[String],
        system_languages: impl FnOnce() -> Vec<String>,
    ) {
        self.locale = resolve(Some(effective), system_languages);
    }

    /// On disconnect/EOF: clear cached snapshot and switch to `Reconnecting` so the badge resets
    /// back to clean icon only. Never overrides `LegacyStatic`.
    pub(crate) fn apply_disconnected(&mut self) {
        if self.mode != ConnectionMode::LegacyStatic {
            self.mode = ConnectionMode::Reconnecting;
            self.snapshot = None;
        }
    }

    /// On `-32601 METHOD_NOT_FOUND` from `menuSubscribe`: permanently fall back to v0.5 static menu.
    pub(crate) fn apply_legacy_daemon(&mut self) {
        self.mode = ConnectionMode::LegacyStatic;
        self.snapshot = None;
    }

    pub(crate) fn badge_text(&self) -> Option<String> {
        match (self.mode, &self.snapshot) {
            (ConnectionMode::Online, Some(snapshot)) => format_badge(snapshot.unread_count, true),
            _ => None,
        }
    }

    pub(crate) fn tooltip(&self, product: &str) -> String {
        match (self.mode, &self.snapshot) {
            (ConnectionMode::Online, Some(snapshot)) => {
                (self.locale.messages().menu.badge_tooltip)(product, snapshot.unread_count)
            }
            _ => product.to_string(),
        }
    }

    /// Build the dynamic top portion of the `NSMenu` in 0ms from cached state and current Unix timestamp.
    pub(crate) fn build_menu_model(&self, now_unix_secs: u64) -> MenuViewModel {
        let m = &self.locale.messages().menu;

        match (self.mode, &self.snapshot) {
            (ConnectionMode::LegacyStatic, _) => MenuViewModel {
                pinned_otp: None,
                section: MenuTopSection::Legacy,
            },
            (ConnectionMode::Connecting | ConnectionMode::Reconnecting, _) | (_, None) => {
                MenuViewModel {
                    pinned_otp: None,
                    section: MenuTopSection::Reconnecting {
                        label: m.status_reconnecting.to_string(),
                    },
                }
            }
            (ConnectionMode::Online, Some(snapshot)) => {
                // 5-minute OTP freshness check on the spot during `menuNeedsUpdate:` (zero timers!).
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
                            let subject_clean =
                                sanitize_and_truncate(&msg.subject, MAX_SUBJECT_CHARS);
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
                            let account =
                                non_empty_sanitized(&msg.account_label, MAX_ACCOUNT_CHARS);
                            (m.masked_unread_item)(account.as_deref(), &age)
                        };

                        let folder = normalize_folder(&msg.folder);
                        let mut submenu = Vec::with_capacity(4);
                        // 1. Always first for effortless keyboard `↓ → ⏎`, VoiceOver, and mouse access.
                        submenu.push(SubmenuEntry {
                            title: m.action_open_in_window.to_string(),
                            action: MenuAction::OpenMessage {
                                account: msg.account.clone(),
                                folder: folder.clone(),
                                uid: msg.uid.clone(),
                            },
                        });
                        // 2. Mark as Read
                        submenu.push(SubmenuEntry {
                            title: m.action_mark_read.to_string(),
                            action: MenuAction::MarkRead {
                                account: msg.account.clone(),
                                folder: folder.clone(),
                                uid: msg.uid.clone(),
                            },
                        });
                        // 3. Archive — rendered ONLY when `has_archive_folder == true` with a non-empty folder.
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
                        // 4. Copy Verification Code — rendered ONLY when `has_otp == true`.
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
    }
}

fn non_empty_sanitized(input: &str, max_chars: usize) -> Option<String> {
    let cleaned = sanitize_and_truncate(input, max_chars);
    (!cleaned.is_empty()).then_some(cleaned)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MenuAction {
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
pub(crate) struct PinnedOtpItem {
    pub(crate) title: String,
    pub(crate) action: MenuAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SubmenuEntry {
    pub(crate) title: String,
    pub(crate) action: MenuAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnreadMenuItem {
    pub(crate) title: String,
    pub(crate) submenu: Vec<SubmenuEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MenuTopSection {
    Online {
        header: String,
        unread_items: Vec<UnreadMenuItem>,
        empty_label: Option<String>,
    },
    Reconnecting {
        label: String,
    },
    Legacy,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MenuViewModel {
    pub(crate) pinned_otp: Option<PinnedOtpItem>,
    pub(crate) section: MenuTopSection,
}

#[cfg(test)]
mod tests {
    use super::*;
    use maild_client::{MenuMessageItem, MenuOtpPointerSummary};

    fn sample_snapshot(now: u64, show_sensitive: bool) -> MenuSnapshot {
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
            rev: 1,
        }
    }

    #[test]
    fn badge_formatting_covers_zero_range_cap_and_offline() {
        assert_eq!(format_badge(0, true), None);
        assert_eq!(format_badge(1, false), None);
        assert_eq!(format_badge(99, false), None);
        assert_eq!(format_badge(1, true), Some("1".into()));
        assert_eq!(format_badge(99, true), Some("99".into()));
        assert_eq!(format_badge(100, true), Some("99+".into()));
        assert_eq!(format_badge(9_999, true), Some("99+".into()));
    }

    #[test]
    fn backoff_schedule_steps_and_cap() {
        let expected_ms = [250, 500, 1_000, 2_000, 4_000, 8_000, 15_000, 30_000, 30_000];
        for (attempt, expected) in expected_ms.iter().enumerate() {
            assert_eq!(
                backoff_base(attempt as u32),
                Duration::from_millis(*expected),
                "attempt={attempt}"
            );
            for seed in 0..25 {
                let d = backoff_delay(attempt as u32, seed);
                assert!(d <= Duration::from_millis(MAX_BACKOFF_MS));
                assert!(d >= Duration::from_millis((*expected * 90) / 100));
            }
        }
    }

    #[test]
    fn text_sanitization_strips_controls_bidi_and_truncates_cjk_safely() {
        // Collapses newlines/tabs and strips ASCII controls & Unicode Bidi overrides.
        let dirty = "Alice\r\n\t\x07\u{202E}Spoof\u{202C}\u{2066}Iso\u{2069}\u{200F}\u{061C}  Bob";
        assert_eq!(sanitize_inline(dirty), "Alice SpoofIso Bob");

        // CJK truncation never slices mid-UTF-8 and respects char limit.
        let cjk = "这是一段非常非常长的中文邮件主题用来测试截断逻辑";
        let truncated = sanitize_and_truncate(cjk, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated, "这是一段非常非常长…");

        // Exact fit does not append ellipsis.
        assert_eq!(truncate_chars("你好世界", 4), "你好世界");
        assert_eq!(truncate_chars("你好世界", 0), "");
        assert_eq!(truncate_chars("你好世界", 1), "…");
    }

    #[test]
    fn otp_five_minute_expiry_checked_on_demand() {
        let now = 1_700_000_000;
        let mut state = MenuState::new(Locale::ZhHans);
        state.apply_snapshot(sample_snapshot(now, true), Vec::new);

        // Before expires_at (now + 270): pinned OTP is shown.
        let model_before = state.build_menu_model(now + 269);
        let otp = model_before.pinned_otp.expect("OTP should be active");
        assert_eq!(otp.title, "Copy Recent Code (GitHub · 4m ago)");
        assert_eq!(
            otp.action,
            MenuAction::CopyOtp {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "101".into(),
            }
        );

        // At or after expires_at: pinned OTP disappears with zero timers.
        let model_expired = state.build_menu_model(now + 270);
        assert!(model_expired.pinned_otp.is_none());
    }

    #[test]
    fn sensitive_and_masked_rendering_and_submenu_gating() {
        let now = 1_700_000_000;

        // 1. show_sensitive = true (English)
        let mut state = MenuState::new(Locale::ZhHans);
        state.apply_snapshot(sample_snapshot(now, true), Vec::new);
        assert_eq!(state.locale(), Locale::En);
        assert_eq!(state.badge_text(), Some("3".into()));
        assert_eq!(state.tooltip("Featherpost"), "Featherpost — 3 unread");

        let model = state.build_menu_model(now);
        let MenuTopSection::Online {
            header,
            unread_items,
            empty_label,
        } = model.section
        else {
            panic!("expected online section");
        };
        assert_eq!(header, "Recent Unread");
        assert!(empty_label.is_none());
        assert_eq!(unread_items.len(), 2);

        // First item: empty folder normalizes to "INBOX", has archive + has OTP => 4 submenu items.
        assert_eq!(unread_items[0].title, "GitHub · Your login code · Just now");
        assert_eq!(unread_items[0].submenu.len(), 4);
        assert_eq!(unread_items[0].submenu[0].title, "Open in Window");
        assert_eq!(
            unread_items[0].submenu[0].action,
            MenuAction::OpenMessage {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "101".into(),
            }
        );
        assert_eq!(unread_items[0].submenu[1].title, "Mark as Read");
        assert_eq!(unread_items[0].submenu[2].title, "Archive");
        assert_eq!(
            unread_items[0].submenu[2].action,
            MenuAction::Archive {
                account: "work".into(),
                folder: "INBOX".into(),
                uid: "101".into(),
                archive_folder: "Archive".into(),
            }
        );
        assert_eq!(unread_items[0].submenu[3].title, "Copy Verification Code");

        // Second item: has_archive_folder = false, has_otp = false => only 2 submenu items.
        assert_eq!(unread_items[1].title, "Alice · Dinner tonight? · 3m ago");
        assert_eq!(unread_items[1].submenu.len(), 2);
        assert_eq!(unread_items[1].submenu[0].title, "Open in Window");
        assert_eq!(unread_items[1].submenu[1].title, "Mark as Read");

        // 2. show_sensitive = false (Chinese)
        let mut masked_snap = sample_snapshot(now, false);
        masked_snap.effective_locales = vec!["zh-Hans".into()];
        // Even if untrusted sender/subject somehow slipped into payload, masked rendering must ignore them!
        masked_snap.recent_otp.as_mut().unwrap().sender_label = "SecretBank".into();
        masked_snap.messages[0].sender_label = "SecretSender".into();
        masked_snap.messages[0].subject = "SecretSubject".into();

        state.apply_snapshot(masked_snap, Vec::new);
        let masked_model = state.build_menu_model(now);
        let masked_otp = masked_model.pinned_otp.expect("masked OTP shown");
        assert_eq!(masked_otp.title, "复制最近验证码（work）");
        assert!(!masked_otp.title.contains("SecretBank"));

        let MenuTopSection::Online { unread_items, .. } = masked_model.section else {
            panic!("expected online section");
        };
        assert_eq!(unread_items[0].title, "来自 work 的未读邮件 · 刚刚");
        assert!(!unread_items[0].title.contains("SecretSender"));
        assert!(!unread_items[0].title.contains("SecretSubject"));
    }

    #[test]
    fn disconnect_clears_badge_and_snapshot_and_legacy_disables_triage() {
        let now = 1_700_000_000;
        let mut state = MenuState::new(Locale::ZhHans);
        state.apply_snapshot(sample_snapshot(now, true), Vec::new);
        assert_eq!(state.badge_text(), Some("3".into()));

        state.apply_disconnected();
        assert_eq!(state.mode(), ConnectionMode::Reconnecting);
        assert_eq!(state.badge_text(), None);
        assert_eq!(state.tooltip("Featherpost"), "Featherpost");
        let model = state.build_menu_model(now);
        assert!(model.pinned_otp.is_none());
        assert_eq!(
            model.section,
            MenuTopSection::Reconnecting {
                label: "Connecting to background…".into()
            }
        );

        state.apply_legacy_daemon();
        assert_eq!(state.mode(), ConnectionMode::LegacyStatic);
        // Subsequent disconnects do not revert LegacyStatic back to Reconnecting.
        state.apply_disconnected();
        assert_eq!(state.mode(), ConnectionMode::LegacyStatic);
        let legacy_model = state.build_menu_model(now);
        assert!(legacy_model.pinned_otp.is_none());
        assert_eq!(legacy_model.section, MenuTopSection::Legacy);
    }

    #[test]
    fn empty_unread_list_shows_no_unread_label() {
        let now = 1_700_000_000;
        let mut state = MenuState::new(Locale::En);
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
