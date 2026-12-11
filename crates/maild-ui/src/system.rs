//! 与操作系统打交道的三件小事（ADR-0033 决策 6/8）：交系统浏览器、保存文件名清洗、原子写文件。
//! 纯函数部分有单测；`open_external` 只在命令层调用。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 只把 `http`/`https` 交给系统浏览器。调用方（命令层）已按链接表分类过一次，这里再校验一次——
/// 两道门都不信任 webview 传来的字符串。
pub fn open_external(url: &str) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("只有 http/https 链接会交给系统浏览器".into());
    }
    if url.chars().any(|ch| ch.is_control()) {
        return Err("链接含控制字符".into());
    }
    let command = launcher(url.trim());
    spawn_and_reap(command)
        .map(|_| ())
        .map_err(|error| format!("无法启动系统浏览器: {error}"))
}

/// 启动外部子进程并由轻量后台线程回收（`child.wait()`），避免在 Unix 上累积 `<defunct>` 僵尸进程；
/// 若创建回收线程失败，则同步等待回收，确保绝不泄漏僵尸进程。
fn spawn_and_reap(mut command: Command) -> std::io::Result<u32> {
    let child = command.spawn()?;
    let pid = child.id();
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let reaper_child = std::sync::Arc::clone(&shared);
    if std::thread::Builder::new()
        .name("maild-ui-reaper".into())
        .spawn(move || {
            if let Some(mut c) = reaper_child.lock().ok().and_then(|mut g| g.take()) {
                let _ = c.wait();
            }
        })
        .is_err()
    {
        if let Some(mut c) = shared.lock().ok().and_then(|mut g| g.take()) {
            let _ = c.wait();
        }
    }
    Ok(pid)
}

/// 固定帮助页（服务商官方设置说明等）交系统浏览器：只收 `https`、必须有主机名、不带
/// userinfo、限长。邮件正文里的链接不走这里——那条路只认文档令牌（`ui_open_link`）。
pub fn open_web_url(url: &str) -> Result<(), String> {
    let url = validate_web_url(url)?;
    open_external(&url)
}

/// [`open_web_url`] 的纯校验部分（便于单测）。返回规范化后的 URL。
pub fn validate_web_url(url: &str) -> Result<String, String> {
    if url.len() > 2048 || url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("链接过长或含空白/控制字符".into());
    }
    let parsed = tauri::Url::parse(url).map_err(|_| "链接无效".to_string())?;
    if parsed.scheme() != "https" {
        return Err("只打开 https 链接".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("链接缺少主机名".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("链接不得携带用户信息".into());
    }
    Ok(parsed.to_string())
}

const MAX_OAUTH_AUTHORIZE_URL_BYTES: usize = 4096;

/// OAuth2 授权跳转 URL 的严格 Rust 侧白名单校验（P1）：
/// 不复用宽泛的 `validate_web_url`，而是锁定 provider 批准的固定 HTTPS 源站、端口与路径，
/// 以及 PKCE S256 与本机 `http://127.0.0.1:<port>` 根路径回调，防止恶意或异常 daemon 重定向到任意站点。
pub fn validate_oauth_authorize_url(provider: &str, url: &str) -> Result<String, String> {
    if url.is_empty()
        || url.len() > MAX_OAUTH_AUTHORIZE_URL_BYTES
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("OAuth 授权链接长度或字符无效".into());
    }
    let parsed = tauri::Url::parse(url).map_err(|_| "OAuth 授权链接无法解析".to_string())?;
    if parsed.scheme() != "https" {
        return Err("OAuth 授权链接必须是 https".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("OAuth 授权链接不得携带用户信息".into());
    }
    if parsed.fragment().is_some() {
        return Err("OAuth 授权链接不得包含 fragment".into());
    }
    let (expected_host, expected_path) = match provider.trim().to_ascii_lowercase().as_str() {
        "microsoft" => ("login.microsoftonline.com", "/common/oauth2/v2.0/authorize"),
        _ => return Err("不支持的 OAuth 服务商".into()),
    };
    if parsed.host_str() != Some(expected_host) {
        return Err("OAuth 授权链接主机不在白名单内".into());
    }
    if parsed.port_or_known_default() != Some(443) || !matches!(parsed.port(), None | Some(443)) {
        return Err("OAuth 授权链接端口无效".into());
    }
    if parsed.path() != expected_path {
        return Err("OAuth 授权链接路径不在白名单内".into());
    }

    let mut response_type: Option<String> = None;
    let mut client_id: Option<String> = None;
    let mut redirect_uri: Option<String> = None;
    let mut state: Option<String> = None;
    let mut code_challenge: Option<String> = None;
    let mut code_challenge_method: Option<String> = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "response_type" => response_type = Some(value.into_owned()),
            "client_id" => client_id = Some(value.into_owned()),
            "redirect_uri" => redirect_uri = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "code_challenge" => code_challenge = Some(value.into_owned()),
            "code_challenge_method" => code_challenge_method = Some(value.into_owned()),
            _ => {}
        }
    }
    if response_type.as_deref() != Some("code")
        || code_challenge_method.as_deref() != Some("S256")
        || client_id.as_deref().is_none_or(str::is_empty)
        || state.as_deref().is_none_or(str::is_empty)
        || code_challenge.as_deref().is_none_or(str::is_empty)
    {
        return Err("OAuth 授权链接缺少必需的授权或 PKCE 参数".into());
    }
    let redirect = redirect_uri
        .as_deref()
        .ok_or_else(|| "OAuth 授权链接缺少 redirect_uri".to_string())?;
    let parsed_redirect =
        tauri::Url::parse(redirect).map_err(|_| "OAuth redirect_uri 无效".to_string())?;
    if parsed_redirect.scheme() != "http"
        || parsed_redirect.host_str() != Some("127.0.0.1")
        || parsed_redirect.port().is_none()
        || !parsed_redirect.username().is_empty()
        || parsed_redirect.password().is_some()
        || parsed_redirect.query().is_some()
        || parsed_redirect.fragment().is_some()
        || !matches!(parsed_redirect.path(), "" | "/")
    {
        return Err("OAuth redirect_uri 必须是本机 127.0.0.1 临时端口根路径".into());
    }
    Ok(parsed.to_string())
}

/// 校验并直接由 Rust 拉起系统浏览器访问 OAuth2 授权页；URL 绝不回传给 WebView。
pub fn open_oauth_authorize_url(provider: &str, url: &str) -> Result<(), String> {
    let validated = validate_oauth_authorize_url(provider, url)?;
    open_external(&validated)
}

#[cfg(target_os = "macos")]
fn launcher(url: &str) -> Command {
    let mut command = Command::new("open");
    command.arg("--").arg(url);
    command
}

#[cfg(target_os = "linux")]
fn launcher(url: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

#[cfg(target_os = "windows")]
fn launcher(url: &str) -> Command {
    // 不经 cmd /c start：`&` 等字符会被 shell 解释。
    let mut command = Command::new("rundll32");
    command.arg("url.dll,FileProtocolHandler").arg(url);
    command
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn launcher(_url: &str) -> Command {
    Command::new("false")
}

/// 保存面板的建议文件名：去掉路径分隔与控制字符、首尾空白与点；空则按 part 序号生成。
pub fn safe_filename(filename: &str, part_index: u32) -> String {
    let cleaned: String = filename
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '_',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        format!("附件-{part_index}")
    } else {
        let mut out = String::new();
        for ch in trimmed.chars() {
            if out.len() + ch.len_utf8() > 200 {
                break;
            }
            out.push(ch);
        }
        out
    }
}

/// 写到同目录临时文件、fsync，再 `rename` 到目标。面板已替用户确认过重名，覆盖是用户的决定；
/// 写失败时临时文件被清理、目标一个字节不动。
pub fn write_atomically(target: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let temp = parent.join(format!(
        ".maild-save-{}-{}.tmp",
        std::process::id(),
        crate::documents::new_token()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map(|_| target.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_urls_must_be_plain_https() {
        assert_eq!(
            validate_web_url("https://service.mail.qq.com/detail/0/75").unwrap(),
            "https://service.mail.qq.com/detail/0/75"
        );
        for bad in [
            "http://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://user:pw@example.com/",
            "https://exa mple.com",
            "https://",
            "mailto:a@b.c",
        ] {
            assert!(validate_web_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn oauth_authorize_url_validation_locks_origin_path_pkce_and_loopback_redirect() {
        let valid = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=305437cf-d1e2-42da-bb81-ac6eb5c4aa87&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&response_mode=query&scope=openid&state=abc123&code_challenge=xyz456&code_challenge_method=S256";
        assert!(validate_oauth_authorize_url("microsoft", valid).is_ok());

        let valid_explicit_443 = "https://login.microsoftonline.com:443/common/oauth2/v2.0/authorize?client_id=305437cf-d1e2-42da-bb81-ac6eb5c4aa87&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210%2F&state=abc123&code_challenge=xyz456&code_challenge_method=S256";
        assert!(validate_oauth_authorize_url("microsoft", valid_explicit_443).is_ok());

        assert!(validate_oauth_authorize_url("google", valid).is_err());
        assert!(validate_oauth_authorize_url("", valid).is_err());

        for bad in [
            // Non-HTTPS
            "http://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            // Unexpected host / lookalike host
            "https://evil.example/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            "https://login.microsoftonline.com.evil.example/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            // Unexpected port
            "https://login.microsoftonline.com:8443/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            // Unexpected path
            "https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize/extra?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            // Userinfo or fragment
            "https://user@login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256",
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=S256#frag",
            // Missing S256 / plain PKCE
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210&state=s&code_challenge=c&code_challenge_method=plain",
            // Non-loopback or non-root redirect_uri
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=https%3A%2F%2Fevil.example&state=s&code_challenge=c&code_challenge_method=S256",
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?client_id=a&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210%2Fcallback&state=s&code_challenge=c&code_challenge_method=S256",
        ] {
            assert!(
                validate_oauth_authorize_url("microsoft", bad).is_err(),
                "must reject {bad}"
            );
        }
    }

    #[test]
    fn only_web_links_reach_the_system_browser() {
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "mailto:a@b",
            "ftp://x",
            "",
            "http://a\nb",
        ] {
            assert!(open_external(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn filenames_are_cleaned_and_never_empty() {
        assert_eq!(safe_filename("季度报告.pdf", 2), "季度报告.pdf");
        // 分隔符换成下划线，首尾的点去掉：不可能再是路径。
        assert_eq!(safe_filename("../../etc/passwd", 2), "_.._etc_passwd");
        assert_eq!(safe_filename("  .hidden  ", 2), "hidden");
        assert_eq!(safe_filename("a\u{0}b\u{7}c", 2), "a b c");
        assert_eq!(safe_filename("", 5), "附件-5");
        assert_eq!(safe_filename("...", 5), "附件-5");
        assert!(safe_filename(&"字".repeat(300), 1).len() <= 200);
    }

    #[test]
    fn atomic_write_lands_the_bytes_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.bin");
        let written = write_atomically(&target, b"hello").unwrap();
        assert_eq!(written, target);
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".maild-save-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // 目标目录不存在：失败且不留临时文件。
        let missing = dir.path().join("nope").join("out.bin");
        assert!(write_atomically(&missing, b"x").is_err());
        assert!(!dir.path().join("nope").exists());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_and_reap_leaves_zero_zombie_children() {
        let mut pids = Vec::with_capacity(20);
        for _ in 0..20 {
            let pid = spawn_and_reap(Command::new("true")).unwrap();
            pids.push(pid);
        }
        // 给短暂子进程与回收线程一点时间完成 wait()。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let remaining_zombies: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|&pid| {
                    let output = Command::new("ps")
                        .args(["-o", "stat=", "-p", &pid.to_string()])
                        .output();
                    matches!(
                        output,
                        Ok(out) if out.status.success()
                            && String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
                    )
                })
                .collect();
            if remaining_zombies.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "spawn_and_reap left zombie processes: {remaining_zombies:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
