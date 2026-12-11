//! 菜单栏文案的语言（ADR-0048 决策 6）。
//!
//! 来源顺序：能连上 daemon 时用 `menu/snapshot` / `preferences/locale` 推送的 `effective` 列表；
//! 连不上或列表为空时，用本进程读到的系统首选语言（`+[NSLocale preferredLanguages]`）。
//! 两条路径都交给 [`maild_l10n::negotiate`] 协商。

use maild_l10n::Locale;

/// 来源顺序规则（纯函数）：daemon 给了非空 `effective` 就用它，否则读系统语言。
pub(crate) fn resolve(
    effective: Option<&[String]>,
    system: impl FnOnce() -> Vec<String>,
) -> Locale {
    match effective {
        Some(effective) if !effective.is_empty() => maild_l10n::negotiate(effective),
        _ => maild_l10n::negotiate(&system()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_preference_wins_and_os_languages_are_the_fallback() {
        let english_os = || vec!["en-US".to_string()];
        let chinese = ["zh-Hans-CN".to_string(), "en".to_string()];
        assert_eq!(resolve(Some(&chinese), english_os), Locale::ZhHans);
        assert_eq!(
            resolve(Some(&["en".to_string()]), || panic!("daemon answered")),
            Locale::En
        );
        // daemon 不可达或应答为空：按系统语言协商；系统也协商不出时回落简体中文。
        assert_eq!(resolve(None, english_os), Locale::En);
        assert_eq!(resolve(Some(&[]), english_os), Locale::En);
        assert_eq!(resolve(None, Vec::new), Locale::ZhHans);
        assert_eq!(resolve(None, || vec!["ja-JP".into()]), Locale::ZhHans);
    }

    #[test]
    fn every_locale_has_distinct_menu_titles() {
        let zh = &Locale::ZhHans.messages().menu;
        let en = &Locale::En.messages().menu;
        assert_eq!(zh.open_inbox, "打开收件箱");
        assert_eq!((zh.quit)("Featherpost"), "退出 Featherpost");
        assert_ne!(zh.open_inbox, en.open_inbox);
        assert!((en.quit)("Featherpost").contains("Featherpost"));
    }
}
