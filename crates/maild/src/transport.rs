//! transport：发送（SMTP，spine 服务之一）。
//!
//! 服务：`Transport`——最小 SMTP 客户端（EHLO / 可选 STARTTLS 或隐式 TLS / MAIL FROM /
//! RCPT TO / DATA，可选 AUTH PLAIN 或 AUTH LOGIN）。发送走 §6 transport seam 的 smtp
//! provider；resend/mailgun 类 Web API provider 是后续插件。
//!
//! ADR-0042：隐式 TLS（465）握手后先读 `220` greeting 再 EHLO（RFC 8314 §3.3）；
//! AUTH 按 EHLO 宣告的机制在 PLAIN / LOGIN 间协商；多地址逐个连接（单地址 10s），
//! 会话内每步读写 30s 超时，防双栈黑洞与服务器假死挂住发信。

use std::any::TypeId;
use std::sync::Arc;
use std::time::Duration;

use cordis::{Context, Plugin, PluginError, Service};
use maild_proxy::{ConnectOptions, ProxyConnector, ProxyStream, ProxyTarget, TargetScheme};
use serde::Deserialize;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use zeroize::Zeroizing;

use crate::account_catalog::AuthMethod;

const MAX_MAILBOX_BYTES: usize = 320;
const MAX_SUBJECT_BYTES: usize = 998;
const MAX_BODY_BYTES: usize = 512 * 1024;
/// 单次 SMTP 多行应答最大行数与单行最大字节数（防恶意服务端耗尽内存）。
const MAX_SMTP_REPLY_LINES: usize = 64;
const MAX_SMTP_REPLY_LINE_BYTES: usize = 8192;

/// DNS 解析上限。
const SMTP_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
/// 单个解析地址的 TCP 连接上限：双栈网络里 IPv6 黑洞不能吃掉整次发信。
const SMTP_CONNECT_TIMEOUT_PER_ADDRESS: Duration = Duration::from_secs(10);
/// 会话内每条命令写入 / 每个响应读取的上限。
pub(crate) const SMTP_STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// DATA 结束符之后等待最终响应的上限（服务器常在此阶段做内容扫描，RFC 5321 建议 10 分钟）。
const SMTP_DATA_ACCEPT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Deserialize)]
pub struct TransportConfig {
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// 空 = 无认证；密码模式按 EHLO 协商 PLAIN/LOGIN，OAuth2 模式仅允许 XOAUTH2。
    #[serde(default)]
    pub username: String,
    /// 密码模式为密码；OAuth2 模式为短期 access_token（由调用方现取现放，Debug 绝不回显）。
    #[serde(default)]
    pub password: String,
    /// "none"（默认，明文）| "starttls"（EHLO 后原连接升级）| "implicit"（465 风格隐式 TLS）。
    #[serde(default = "default_tls")]
    pub tls: String,
    /// 跳过证书校验（仅测试/自签场景；生产必须 false，走系统根证书）。
    #[serde(default)]
    pub accept_invalid_certs: bool,
    /// 认证方式（默认 Password；OAuth2 严格要求 TLS 且仅允许 XOAUTH2）。
    #[serde(default)]
    pub auth: AuthMethod,
}

impl std::fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportConfig")
            .field("server", &self.server)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("tls", &self.tls)
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .field("auth", &self.auth)
            .finish()
    }
}

fn default_port() -> u16 {
    25
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

fn default_tls() -> String {
    "none".into()
}

impl Default for TransportConfig {
    /// 与 serde 默认值一致。
    fn default() -> Self {
        TransportConfig {
            server: String::new(),
            port: default_port(),
            username: String::new(),
            password: String::new(),
            tls: default_tls(),
            accept_invalid_certs: false,
            auth: AuthMethod::Password,
        }
    }
}

impl Service for TransportConfig {
    fn name(&self) -> &'static str {
        "transport.config"
    }
}

/// 发送服务（spine `ctx.transport` 的最小形态）。
pub struct Transport {
    cfg: TransportConfig,
    proxy: Option<Arc<crate::proxy_preference::ProxyService>>,
    account_id: Option<String>,
}

impl Service for Transport {
    fn name(&self) -> &'static str {
        "transport"
    }
}

#[derive(Debug)]
pub struct DeliveryFailure {
    pub uncertain: bool,
    pub detail: String,
}

impl Transport {
    /// 用任意参数构造发送器（per-account 发信复用同一实现）。
    pub fn from_config(cfg: TransportConfig) -> Self {
        Self {
            cfg,
            proxy: None,
            account_id: None,
        }
    }

    /// 构造带全局代理服务的发送器。
    pub fn from_config_with_proxy(
        cfg: TransportConfig,
        proxy: Option<Arc<crate::proxy_preference::ProxyService>>,
    ) -> Self {
        Self {
            cfg,
            proxy,
            account_id: None,
        }
    }

    /// 构造带账户作用域代理上下文的发送器。
    pub fn from_config_with_proxy_and_account(
        cfg: TransportConfig,
        proxy: Option<Arc<crate::proxy_preference::ProxyService>>,
        account_id: Option<String>,
    ) -> Self {
        Self {
            cfg,
            proxy,
            account_id,
        }
    }

    /// 发一封纯文本邮件。错误包含失败阶段和响应码，不回显可能携带凭据的服务端文本。
    ///
    /// 保留给既有调用方与 `send` RPC 的最简形态；富消息走 [`Transport::send_message`]。
    pub async fn send(
        &self,
        from: &str,
        to: &str,
        subject: &str,
        body: &str,
    ) -> Result<(), String> {
        validate_message(from, to, subject, body)?;
        let message = crate::compose::OutgoingMessage {
            from: from.to_string(),
            to: vec![to.to_string()],
            subject: subject.to_string(),
            body: body.to_string(),
            message_id: crate::compose::new_message_id(from, unix_now()),
            date_unix: unix_now(),
            ..Default::default()
        };
        self.send_message(&message).await.map(|_| ())
    }

    /// 组装并投递一封完整的邮件（ADR-0028）。返回组装出的报文——调用方需要它来
    /// `APPEND` 到已发送，且必须是**同一份**字节。
    ///
    /// 信封收件人是 to + cc + bcc 的并集；**Bcc 只在这里出现，不在报文头里**。
    pub async fn send_message(
        &self,
        message: &crate::compose::OutgoingMessage,
    ) -> Result<String, String> {
        self.send_message_checked(message)
            .await
            .map_err(|e| e.detail)
    }
    pub async fn send_message_checked(
        &self,
        message: &crate::compose::OutgoingMessage,
    ) -> Result<String, DeliveryFailure> {
        let recipients = message.envelope_recipients();
        if recipients.is_empty() || recipients.len() > crate::compose::MAX_RECIPIENTS {
            return Err(DeliveryFailure {
                uncertain: false,
                detail: "收件人数量无效".into(),
            });
        }
        let raw = crate::compose::assemble(message);
        let mut uncertain = false;
        self.deliver(&message.from, &recipients, &raw, &mut uncertain)
            .await
            .map_err(|detail| DeliveryFailure { uncertain, detail })?;
        Ok(raw)
    }

    async fn deliver(
        &self,
        from: &str,
        recipients: &[String],
        raw: &str,
        uncertain: &mut bool,
    ) -> Result<(), String> {
        if !matches!(self.cfg.tls.as_str(), "none" | "starttls" | "implicit") {
            return Err(format!(
                "SMTP TLS 模式无效: {}（仅支持 none/starttls/implicit）",
                self.cfg.tls
            ));
        }
        if self.cfg.auth == AuthMethod::OAuth2 && self.cfg.tls == "none" {
            return Err("OAuth2 发信拒绝明文 SMTP 连接".into());
        }

        let connector = self
            .proxy
            .as_ref()
            .map(|p| {
                let mut defaults = maild_proxy::ProxyContextDefaults::mail();
                if let Some(account_id) = self.account_id.as_deref().filter(|s| !s.is_empty()) {
                    defaults = defaults.with_account_id(account_id);
                }
                p.connector_with_context(defaults)
            })
            .unwrap_or_else(ProxyConnector::direct_only);
        let scheme = if self.cfg.tls == "implicit" {
            TargetScheme::Smtps
        } else {
            TargetScheme::Smtp
        };
        let stream = connect_smtp(&connector, &self.cfg.server, self.cfg.port, scheme).await?;

        match self.cfg.tls.as_str() {
            "none" => {
                self.run_transaction(stream, true, from, recipients, raw, uncertain)
                    .await
            }
            "starttls" => {
                let tls = self.upgrade_starttls(stream).await?;
                self.run_transaction(tls, false, from, recipients, raw, uncertain)
                    .await
            }
            "implicit" => {
                // 465 风格（RFC 8314 §3.3）：connect 后立即 TLS 握手；握手完成后服务器
                // **先发 `220` greeting**，读完才能 EHLO——否则会把 220 当成 EHLO 响应，
                // 后续 AUTH/MAIL 全部错位。
                let connector = build_tls_connector(self.cfg.accept_invalid_certs)?;
                let tls = with_step_timeout(
                    connector.connect(&self.cfg.server, stream),
                    "SMTP TLS 握手超时",
                )
                .await?
                .map_err(|e| format!("SMTP TLS 握手失败: {e}"))?;
                self.run_transaction(tls, true, from, recipients, raw, uncertain)
                    .await
            }
            _ => unreachable!("TLS 模式已校验"),
        }
    }

    async fn upgrade_starttls(
        &self,
        mut stream: ProxyStream,
    ) -> Result<tokio_native_tls::TlsStream<ProxyStream>, String> {
        // STARTTLS 响应后紧跟 TLS 帧；协商阶段逐字节读，不能让 BufReader 预取握手字节。
        let greeting = read_reply_exact(&mut stream, "greeting").await?;
        expect_class(&greeting, "greeting", 2)?;

        write_command(&mut stream, b"EHLO maild\r\n", "首次 EHLO").await?;
        let ehlo = read_reply_exact(&mut stream, "首次 EHLO").await?;
        expect_class(&ehlo, "首次 EHLO", 2)?;
        if !ehlo.has_capability("STARTTLS") {
            return Err("SMTP 首次 EHLO 未声明 STARTTLS，拒绝降级为明文".into());
        }

        write_command(&mut stream, b"STARTTLS\r\n", "STARTTLS").await?;
        let starttls = read_reply_exact(&mut stream, "STARTTLS").await?;
        if starttls.code != 220 {
            return Err(format!(
                "SMTP STARTTLS 被拒（期望 220，收到 {}）",
                starttls.code
            ));
        }

        let connector = build_tls_connector(self.cfg.accept_invalid_certs)?;
        with_step_timeout(
            connector.connect(&self.cfg.server, stream),
            "SMTP TLS 握手超时",
        )
        .await?
        .map_err(|e| format!("SMTP TLS 握手失败: {e}"))
    }

    async fn run_transaction<S>(
        &self,
        stream: S,
        expect_greeting: bool,
        from: &str,
        recipients: &[String],
        raw: &str,
        uncertain: &mut bool,
    ) -> Result<(), String>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (r, mut w) = tokio::io::split(stream);
        let mut reader = BufReader::new(r);

        if expect_greeting {
            let greeting = read_reply(&mut reader, "greeting").await?;
            expect_class(&greeting, "greeting", 2)?;
        }

        let ehlo_phase = if expect_greeting {
            "EHLO"
        } else {
            "TLS 后 EHLO"
        };
        write_command(&mut w, b"EHLO maild\r\n", ehlo_phase).await?;
        let ehlo = read_reply(&mut reader, ehlo_phase).await?;
        expect_class(&ehlo, ehlo_phase, 2)?;

        if !self.cfg.username.is_empty() {
            let mechanism = match self.cfg.auth {
                AuthMethod::Password => {
                    // 密码账户未宣告 AUTH 时保留既有行为（直接尝试 PLAIN，由服务器裁决）。
                    select_auth_mechanism(&ehlo).unwrap_or(AuthMechanism::Plain)
                }
                AuthMethod::OAuth2 => {
                    // OAuth 账户必须在 TLS 后第二次 EHLO 明确宣告 XOAUTH2，严禁回落 PLAIN/LOGIN。
                    select_auth_mechanism_for_mode(&ehlo, AuthMethod::OAuth2).map_err(|_| {
                        "SMTP 服务器未声明 XOAUTH2 认证能力，拒绝降级为密码认证".to_string()
                    })?
                }
            };
            smtp_authenticate(
                &mut reader,
                &mut w,
                mechanism,
                &self.cfg.username,
                &self.cfg.password,
            )
            .await
            .map_err(|error| error.detail)?;
        }

        write_command(
            &mut w,
            format!("MAIL FROM:<{from}>\r\n").as_bytes(),
            "MAIL FROM",
        )
        .await?;
        let mail_from = read_reply(&mut reader, "MAIL FROM").await?;
        expect_class(&mail_from, "MAIL FROM", 2)?;
        for recipient in recipients {
            write_command(
                &mut w,
                format!("RCPT TO:<{recipient}>\r\n").as_bytes(),
                "RCPT TO",
            )
            .await?;
            let rcpt_to = read_reply(&mut reader, "RCPT TO").await?;
            expect_class(&rcpt_to, "RCPT TO", 2)?;
        }
        write_command(&mut w, b"DATA\r\n", "DATA").await?;
        let data = read_reply(&mut reader, "DATA").await?;
        expect_class(&data, "DATA", 3)?;

        let payload = format!("{}.\r\n", encode_smtp_body(raw));
        *uncertain = true;
        write_command_within(
            &mut w,
            payload.as_bytes(),
            "DATA 内容",
            data_write_timeout(payload.len()),
        )
        .await?;
        let data_body =
            read_reply_within(&mut reader, "DATA 内容", SMTP_DATA_ACCEPT_TIMEOUT).await?;
        if matches!(data_body.code / 100, 4 | 5) {
            *uncertain = false;
        }
        expect_class(&data_body, "DATA 内容", 2)?;

        // DATA 2xx is the acceptance boundary. QUIT cannot turn an accepted message into failure.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            write_command(&mut w, b"QUIT\r\n", "QUIT"),
        )
        .await;
        Ok(())
    }
}

pub(crate) struct SmtpReply {
    pub(crate) code: u16,
    lines: Vec<String>,
}

impl SmtpReply {
    pub(crate) fn has_capability(&self, capability: &str) -> bool {
        self.lines.iter().any(|line| {
            line.get(4..)
                .and_then(|text| text.split_ascii_whitespace().next())
                .is_some_and(|word| word.eq_ignore_ascii_case(capability))
        })
    }

    /// EHLO 是否宣告了认证能力（`AUTH ...` 或旧式 `AUTH=...`）。
    pub(crate) fn advertises_auth(&self) -> bool {
        self.has_capability("AUTH") || self.auth_lines().next().is_some()
    }

    /// EHLO 宣告的 SASL 机制（大写、去重、保序）。同时兼容 `250-AUTH PLAIN LOGIN`
    /// 与旧式 `250-AUTH=PLAIN LOGIN`，关键字大小写不敏感。
    pub(crate) fn auth_mechanisms(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for mechanisms in self.auth_lines() {
            for mechanism in mechanisms {
                let mechanism = mechanism.to_ascii_uppercase();
                if !mechanism.is_empty() && !out.contains(&mechanism) {
                    out.push(mechanism);
                }
            }
        }
        out
    }

    /// 每个 AUTH 能力行里的机制 token 序列。
    fn auth_lines(&self) -> impl Iterator<Item = Vec<&str>> {
        self.lines.iter().filter_map(|line| {
            let mut words = line.get(4..)?.split_ascii_whitespace();
            let first = words.next()?;
            let keyword = first.get(..4)?;
            if !keyword.eq_ignore_ascii_case("AUTH") {
                return None;
            }
            let rest = &first[4..];
            let mut mechanisms = Vec::new();
            if let Some(inline) = rest.strip_prefix('=') {
                mechanisms.push(inline);
            } else if !rest.is_empty() {
                return None; // 例如 AUTHX：不是 AUTH 关键字
            }
            mechanisms.extend(words);
            Some(mechanisms)
        })
    }
}

/// 本客户端支持的 SASL 机制。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMechanism {
    Plain,
    Login,
    Xoauth2,
}

/// 按 EHLO 宣告选择密码账户的认证机制：
/// - 宣告了 PLAIN，或只有裸 `AUTH` 未列子机制 → PLAIN；
/// - 未宣告 PLAIN 但宣告了 LOGIN → LOGIN；
/// - 完全未宣告 AUTH → `Err(None)`（由调用方决定是否硬试）；
/// - 只宣告了其他机制（如 XOAUTH2 / CRAM-MD5）→ `Err(Some(机制列表))`。
pub(crate) fn select_auth_mechanism(ehlo: &SmtpReply) -> Result<AuthMechanism, Option<Vec<String>>> {
    if !ehlo.advertises_auth() {
        return Err(None);
    }
    let mechanisms = ehlo.auth_mechanisms();
    if mechanisms.is_empty() || mechanisms.iter().any(|m| m == "PLAIN") {
        Ok(AuthMechanism::Plain)
    } else if mechanisms.iter().any(|m| m == "LOGIN") {
        Ok(AuthMechanism::Login)
    } else {
        Err(Some(mechanisms))
    }
}

/// 按账户认证方式选择 SMTP SASL 机制：
/// - `Password`：复用 [`select_auth_mechanism`]；
/// - `OAuth2`：仅当 EHLO 明确宣告 `XOAUTH2` 时返回 `Ok(AuthMechanism::Xoauth2)`，严禁回落 PLAIN/LOGIN。
pub(crate) fn select_auth_mechanism_for_mode(
    ehlo: &SmtpReply,
    mode: AuthMethod,
) -> Result<AuthMechanism, Option<Vec<String>>> {
    match mode {
        AuthMethod::Password => select_auth_mechanism(ehlo),
        AuthMethod::OAuth2 => {
            if !ehlo.advertises_auth() {
                return Err(None);
            }
            let mechanisms = ehlo.auth_mechanisms();
            if mechanisms.iter().any(|m| m == "XOAUTH2") {
                Ok(AuthMechanism::Xoauth2)
            } else {
                Err(Some(mechanisms))
            }
        }
    }
}

/// AUTH 失败的分类：probe 据此给固定中文诊断，transport 直接用 `detail`。
#[derive(Debug)]
pub(crate) struct SmtpAuthError {
    pub(crate) kind: SmtpAuthErrorKind,
    /// 不含服务器原文与秘密（只有阶段与响应码）。
    pub(crate) detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmtpAuthErrorKind {
    /// 网络读写失败或超时。
    Io,
    /// 服务器给了 4xx（临时失败）。
    Temporary,
    /// 服务器给了 5xx 或非预期响应码（凭据被拒）。
    Rejected,
    /// 组织或邮箱策略禁用了 SMTP AUTH（如 Exchange Online `535 5.7.139`）。
    SmtpAuthDisabled,
}

/// 内部识别 Exchange Online / M365 组织策略禁用 SMTP AUTH（绝不透传服务器原文）。
fn is_smtp_auth_disabled_reply(reply: &SmtpReply) -> bool {
    if reply.code != 535 {
        return false;
    }
    reply.lines.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("5.7.139")
            || lower.contains("smtpclientauthentication is disabled")
            || lower.contains("smtp client authentication is disabled")
    })
}

/// 执行一次 SMTP 认证。所有含秘密的临时缓冲（明文拼接、base64、命令行）用
/// [`Zeroizing`] 包裹，写出后立即清零释放。普通发信、富消息发信与 probe 共用本实现。
pub(crate) async fn smtp_authenticate<R, W>(
    reader: &mut R,
    writer: &mut W,
    mechanism: AuthMechanism,
    username: &str,
    password: &str,
) -> Result<(), SmtpAuthError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match mechanism {
        AuthMechanism::Plain => {
            let command = {
                let plain = Zeroizing::new(format!("\0{username}\0{password}"));
                let encoded = Zeroizing::new(b64_encode(plain.as_bytes()));
                Zeroizing::new(format!("AUTH PLAIN {}\r\n", encoded.as_str()))
            };
            auth_write(writer, command.as_bytes(), "AUTH").await?;
            drop(command);
            let reply = auth_read(reader, "AUTH").await?;
            auth_expect(&reply, "AUTH", 2)
        }
        AuthMechanism::Login => {
            auth_write(writer, b"AUTH LOGIN\r\n", "AUTH LOGIN").await?;
            let challenge = auth_read(reader, "AUTH LOGIN").await?;
            auth_expect_code(&challenge, "AUTH LOGIN", 334)?;

            let user_line = {
                let encoded = Zeroizing::new(b64_encode(username.as_bytes()));
                Zeroizing::new(format!("{}\r\n", encoded.as_str()))
            };
            auth_write(writer, user_line.as_bytes(), "AUTH LOGIN 用户名").await?;
            drop(user_line);
            let challenge = auth_read(reader, "AUTH LOGIN 用户名").await?;
            auth_expect_code(&challenge, "AUTH LOGIN 用户名", 334)?;

            let pass_line = {
                let encoded = Zeroizing::new(b64_encode(password.as_bytes()));
                Zeroizing::new(format!("{}\r\n", encoded.as_str()))
            };
            auth_write(writer, pass_line.as_bytes(), "AUTH LOGIN 密码").await?;
            drop(pass_line);
            let reply = auth_read(reader, "AUTH LOGIN 密码").await?;
            auth_expect(&reply, "AUTH", 2)
        }
        AuthMechanism::Xoauth2 => {
            // 采用微软两步式：先发 `AUTH XOAUTH2`，兼容 `334 ` 与裸三字节 `334`，
            // 再发单行无折行 Base64（支持超过 512 字节的长 JWT），仅 `235` 视为成功。
            auth_write(writer, b"AUTH XOAUTH2\r\n", "AUTH XOAUTH2").await?;
            let initial = auth_read(reader, "AUTH XOAUTH2").await?;
            if initial.code != 334 {
                return Err(xoauth2_rejected(&initial, "AUTH XOAUTH2"));
            }

            let response_line = {
                let mut raw = Zeroizing::new(Vec::with_capacity(
                    username.len() + password.len() + 24,
                ));
                raw.extend_from_slice(b"user=");
                raw.extend_from_slice(username.as_bytes());
                raw.push(0x01);
                raw.extend_from_slice(b"auth=Bearer ");
                raw.extend_from_slice(password.as_bytes());
                raw.push(0x01);
                raw.push(0x01);
                let encoded = Zeroizing::new(b64_encode(&raw));
                let mut line = Zeroizing::new(Vec::with_capacity(encoded.len() + 2));
                line.extend_from_slice(encoded.as_bytes());
                line.extend_from_slice(b"\r\n");
                line
            };
            auth_write(writer, &response_line, "AUTH XOAUTH2 凭据").await?;
            drop(response_line);

            let reply = auth_read(reader, "AUTH XOAUTH2 凭据").await?;
            if reply.code == 235 {
                return Ok(());
            }
            if reply.code == 334 {
                // 服务端给出错误质询（Base64 JSON）：按协议回一次空 CRLF 并读完最终 535；
                // 若再次收到 334 则立即断开，绝不陷入质询循环。
                auth_write(writer, b"\r\n", "AUTH XOAUTH2 错误确认").await?;
                let final_reply = auth_read(reader, "AUTH XOAUTH2 错误确认").await?;
                if final_reply.code == 334 {
                    return Err(SmtpAuthError {
                        kind: SmtpAuthErrorKind::Rejected,
                        detail: "SMTP AUTH XOAUTH2 收到重复 334 质询，已断开".into(),
                    });
                }
                return Err(xoauth2_rejected(&final_reply, "AUTH XOAUTH2"));
            }
            Err(xoauth2_rejected(&reply, "AUTH XOAUTH2"))
        }
    }
}

fn xoauth2_rejected(reply: &SmtpReply, phase: &str) -> SmtpAuthError {
    if is_smtp_auth_disabled_reply(reply) {
        return SmtpAuthError {
            kind: SmtpAuthErrorKind::SmtpAuthDisabled,
            detail: format!("SMTP {phase} 被组织或邮箱策略禁用（收到 {}）", reply.code),
        };
    }
    auth_rejected(reply, phase)
}

async fn auth_write<W>(writer: &mut W, bytes: &[u8], phase: &str) -> Result<(), SmtpAuthError>
where
    W: AsyncWrite + Unpin,
{
    write_command(writer, bytes, phase)
        .await
        .map_err(|detail| SmtpAuthError {
            kind: SmtpAuthErrorKind::Io,
            detail,
        })
}

async fn auth_read<R>(reader: &mut R, phase: &str) -> Result<SmtpReply, SmtpAuthError>
where
    R: AsyncBufRead + Unpin,
{
    read_reply(reader, phase)
        .await
        .map_err(|detail| SmtpAuthError {
            kind: SmtpAuthErrorKind::Io,
            detail,
        })
}

fn auth_rejected(reply: &SmtpReply, phase: &str) -> SmtpAuthError {
    SmtpAuthError {
        kind: if reply.code / 100 == 4 {
            SmtpAuthErrorKind::Temporary
        } else {
            SmtpAuthErrorKind::Rejected
        },
        detail: format!("SMTP {phase} 被拒（收到 {}）", reply.code),
    }
}

fn auth_expect(reply: &SmtpReply, phase: &str, class: u16) -> Result<(), SmtpAuthError> {
    if reply.code / 100 == class {
        Ok(())
    } else {
        Err(auth_rejected(reply, phase))
    }
}

fn auth_expect_code(reply: &SmtpReply, phase: &str, code: u16) -> Result<(), SmtpAuthError> {
    if reply.code == code {
        Ok(())
    } else {
        Err(auth_rejected(reply, phase))
    }
}

/// 经 [`ProxyConnector`] 建立到 SMTP 服务器的直连或代理隧道连接。错误不含服务器或代理密码原文。
async fn connect_smtp(
    connector: &ProxyConnector,
    server: &str,
    port: u16,
    scheme: TargetScheme,
) -> Result<ProxyStream, String> {
    let target = ProxyTarget::new(server, port, scheme);
    let opts = ConnectOptions {
        connect_per_addr: SMTP_CONNECT_TIMEOUT_PER_ADDRESS,
        connect_total: SMTP_RESOLVE_TIMEOUT + SMTP_CONNECT_TIMEOUT_PER_ADDRESS,
        proxy_handshake: SMTP_STEP_TIMEOUT,
        tcp_nodelay: true,
        tcp_keepalive: false,
        addr_policy: None,
    };
    connector
        .connect(&target, opts)
        .await
        .map(|(stream, _route)| stream)
        .map_err(|e| format!("连接 SMTP {server}:{port} 失败: {e}"))
}

async fn with_step_timeout<F, T>(future: F, timeout_detail: &str) -> Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    tokio::time::timeout(SMTP_STEP_TIMEOUT, future)
        .await
        .map_err(|_| timeout_detail.to_string())
}

/// DATA 正文写入上限：30s 基线 + 每 16 KiB 1s（慢上行也能送完大附件），封顶 15 分钟。
fn data_write_timeout(len: usize) -> Duration {
    let scaled = SMTP_STEP_TIMEOUT.as_secs() + (len as u64) / (16 * 1024);
    Duration::from_secs(scaled.min(15 * 60))
}

pub(crate) async fn write_command<W>(writer: &mut W, command: &[u8], phase: &str) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    write_command_within(writer, command, phase, SMTP_STEP_TIMEOUT).await
}

async fn write_command_within<W>(
    writer: &mut W,
    command: &[u8],
    phase: &str,
    limit: Duration,
) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let write = async {
        writer.write_all(command).await?;
        writer.flush().await
    };
    match tokio::time::timeout(limit, write).await {
        Ok(result) => result.map_err(|e| format!("SMTP {phase} 写入失败: {e}")),
        Err(_) => Err(format!("SMTP {phase} 写入超时")),
    }
}

pub(crate) async fn read_reply<R>(reader: &mut R, phase: &str) -> Result<SmtpReply, String>
where
    R: AsyncBufRead + Unpin,
{
    read_reply_within(reader, phase, SMTP_STEP_TIMEOUT).await
}

async fn read_reply_within<R>(reader: &mut R, phase: &str, limit: Duration) -> Result<SmtpReply, String>
where
    R: AsyncBufRead + Unpin,
{
    tokio::time::timeout(limit, read_reply_untimed(reader, phase))
        .await
        .unwrap_or_else(|_| Err(format!("SMTP {phase} 等待响应超时")))
}

async fn read_reply_untimed<R>(reader: &mut R, phase: &str) -> Result<SmtpReply, String>
where
    R: AsyncBufRead + Unpin,
{
    let mut lines = Vec::new();
    loop {
        if lines.len() >= MAX_SMTP_REPLY_LINES {
            return Err(format!("SMTP {phase} 多行响应超过行数上限"));
        }
        let line = read_line_bounded(reader, phase).await?;
        let continued = reply_continues(&line, phase)?;
        lines.push(line);
        if !continued {
            return make_reply(lines, phase);
        }
    }
}

async fn read_line_bounded<R>(reader: &mut R, phase: &str) -> Result<String, String>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("SMTP {phase} 读取响应失败: {e}"))?;
        if available.is_empty() {
            return Err(format!("SMTP {phase} 响应前连接被服务端关闭"));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(pos) > MAX_SMTP_REPLY_LINE_BYTES {
                return Err(format!("SMTP {phase} 单行响应超过长度上限"));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > MAX_SMTP_REPLY_LINE_BYTES {
            return Err(format!("SMTP {phase} 单行响应超过长度上限"));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
    Ok(String::from_utf8_lossy(&buf)
        .trim_end_matches('\r')
        .to_string())
}

pub(crate) async fn read_reply_exact<S>(stream: &mut S, phase: &str) -> Result<SmtpReply, String>
where
    S: AsyncRead + Unpin,
{
    tokio::time::timeout(SMTP_STEP_TIMEOUT, read_reply_exact_untimed(stream, phase))
        .await
        .unwrap_or_else(|_| Err(format!("SMTP {phase} 等待响应超时")))
}

async fn read_reply_exact_untimed<S>(stream: &mut S, phase: &str) -> Result<SmtpReply, String>
where
    S: AsyncRead + Unpin,
{
    let mut lines = Vec::new();
    loop {
        if lines.len() >= MAX_SMTP_REPLY_LINES {
            return Err(format!("SMTP {phase} 多行响应超过行数上限"));
        }
        let line = read_line_exact(stream)
            .await
            .map_err(|e| format!("SMTP {phase} 读取响应失败: {e}"))?;
        let continued = reply_continues(&line, phase)?;
        lines.push(line);
        if !continued {
            return make_reply(lines, phase);
        }
    }
}

fn reply_continues(line: &str, phase: &str) -> Result<bool, String> {
    let bytes = line.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(format!("SMTP {phase} 响应格式无效"));
    }
    // RFC 5321 §4.2.1 允许无文本的裸 3 位响应码（如微软 Exchange Online SMTP 的 `334\r\n`）。
    if bytes.len() == 3 {
        return Ok(false);
    }
    match bytes[3] {
        b'-' => Ok(true),
        b' ' => Ok(false),
        _ => Err(format!("SMTP {phase} 响应格式无效")),
    }
}

fn make_reply(lines: Vec<String>, phase: &str) -> Result<SmtpReply, String> {
    let code = lines[0][..3]
        .parse::<u16>()
        .map_err(|e| format!("SMTP {phase} 响应码无效: {e}"))?;
    if lines.iter().any(|line| line[..3] != lines[0][..3]) {
        return Err(format!("SMTP {phase} 多行响应码不一致"));
    }
    Ok(SmtpReply { code, lines })
}

pub(crate) fn expect_class(reply: &SmtpReply, phase: &str, expected: u16) -> Result<(), String> {
    if reply.code / 100 != expected {
        return Err(format!("SMTP {phase} 被拒（收到 {}）", reply.code));
    }
    Ok(())
}

pub(crate) fn build_tls_connector(
    accept_invalid_certs: bool,
) -> Result<tokio_native_tls::TlsConnector, String> {
    let mut builder = native_tls::TlsConnector::builder();
    // 受管路径恒传 false；只有 debug 构建下的 hermetic 环境变量能打开自签豁免。
    if accept_invalid_certs || crate::credential::test_accept_invalid_certs() {
        builder.danger_accept_invalid_certs(true);
    }
    let connector = builder
        .build()
        .map_err(|e| format!("SMTP TLS connector 构建失败: {e}"))?;
    Ok(tokio_native_tls::TlsConnector::from(connector))
}

pub(crate) async fn read_line_exact<S>(stream: &mut S) -> Result<String, tokio::io::Error>
where
    S: AsyncRead + Unpin,
{
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::UnexpectedEof,
                "连接在 SMTP 响应行结束前关闭",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        if line.len() >= MAX_SMTP_REPLY_LINE_BYTES {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::InvalidData,
                "SMTP 响应行超过长度上限",
            ));
        }
        line.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&line)
        .trim_end_matches('\r')
        .to_string())
}

pub(crate) fn validate_message(
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    validate_mailbox("from", from)?;
    validate_mailbox("to", to)?;
    if subject.len() > MAX_SUBJECT_BYTES {
        return Err(format!("subject 过长（上限 {MAX_SUBJECT_BYTES} 字节）"));
    }
    if subject.chars().any(char::is_control) {
        return Err("subject 不能包含控制字符".into());
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(format!("body 过长（上限 {MAX_BODY_BYTES} 字节）"));
    }
    if body.contains('\0') {
        return Err("body 不能包含 NUL".into());
    }
    Ok(())
}

pub(crate) fn validate_mailbox(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} 必填"));
    }
    if value.len() > MAX_MAILBOX_BYTES {
        return Err(format!("{label} 过长（上限 {MAX_MAILBOX_BYTES} 字节）"));
    }
    let Some((local, domain)) = value.split_once('@') else {
        return Err(format!("{label} 不是有效邮箱地址"));
    };
    let local_valid = !local.is_empty()
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'/'
                        | b'='
                        | b'?'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'{'
                        | b'|'
                        | b'}'
                        | b'~'
                        | b'.'
                )
        });
    let domain_valid = !domain.is_empty()
        && domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    if !local_valid || !domain_valid {
        return Err(format!("{label} 不是有效邮箱地址"));
    }
    Ok(())
}

/// SMTP DATA 传输：统一 CRLF，并对行首 `.` 做 dot-stuffing。
fn encode_smtp_body(body: &str) -> String {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len() + 2);
    let mut lines = normalized.split('\n').peekable();
    while let Some(line) = lines.next() {
        if line.is_empty() && lines.peek().is_none() && normalized.ends_with('\n') {
            break;
        }
        if line.starts_with('.') {
            out.push('.');
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

/// 最小 base64（标准字母表 + 填充），AUTH PLAIN / AUTH LOGIN 与 MIME 编码共用。
pub fn b64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// transport 插件：inject 配置 → provide Transport。
pub struct TransportPlugin;

impl Plugin for TransportPlugin {
    fn inject(&self) -> Vec<TypeId> {
        vec![TypeId::of::<TransportConfig>()]
    }

    fn apply(&self, ctx: &Context) -> Result<(), PluginError> {
        let cfg = ctx.get::<TransportConfig>().expect("inject 就绪");
        let proxy = ctx.get::<crate::proxy_preference::ProxyService>();
        ctx.provide::<Transport>(Arc::new(Transport {
            cfg: cfg.as_ref().clone(),
            proxy,
            account_id: None,
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_smtp_command_and_header_injection() {
        assert!(validate_message(
            "a@test.local\r\nRCPT TO:<x@test.local>",
            "b@test.local",
            "",
            ""
        )
        .is_err());
        assert!(validate_message("a@test.local", "b@test.local", "ok\r\nBcc: x", "").is_err());
        assert!(validate_message("a,b@test.local", "b@test.local", "", "").is_err());
        assert!(validate_message("a@test.local", "b@-test.local", "", "").is_err());
        assert!(validate_message("first.last+tag@test.local", "b@test.local", "", "").is_ok());
    }

    fn reply(lines: &[&str]) -> SmtpReply {
        make_reply(lines.iter().map(|line| line.to_string()).collect(), "EHLO").unwrap()
    }

    #[test]
    fn auth_mechanisms_parse_both_syntaxes_case_insensitively() {
        let ehlo = reply(&[
            "250-mx.example",
            "250-auth plain Login",
            "250-AUTH=PLAIN LOGIN XOAUTH2",
            "250-AUTHX FOO",
            "250 SIZE 1000",
        ]);
        assert!(ehlo.advertises_auth());
        assert_eq!(ehlo.auth_mechanisms(), vec!["PLAIN", "LOGIN", "XOAUTH2"]);

        let legacy_only = reply(&["250-mx.example", "250 AUTH=LOGIN"]);
        assert!(legacy_only.advertises_auth());
        assert_eq!(legacy_only.auth_mechanisms(), vec!["LOGIN"]);

        let none = reply(&["250-mx.example", "250 AUTHX PLAIN"]);
        assert!(!none.advertises_auth());
        assert!(none.auth_mechanisms().is_empty());
    }

    #[test]
    fn auth_mechanism_selection_prefers_plain_then_login() {
        let both = reply(&["250-x", "250 AUTH LOGIN PLAIN"]);
        assert_eq!(select_auth_mechanism(&both), Ok(AuthMechanism::Plain));
        let bare = reply(&["250-x", "250 AUTH"]);
        assert_eq!(select_auth_mechanism(&bare), Ok(AuthMechanism::Plain));
        let login = reply(&["250-x", "250 AUTH LOGIN CRAM-MD5"]);
        assert_eq!(select_auth_mechanism(&login), Ok(AuthMechanism::Login));
        let legacy_login = reply(&["250-x", "250 AUTH=LOGIN"]);
        assert_eq!(select_auth_mechanism(&legacy_login), Ok(AuthMechanism::Login));
        let oauth_only = reply(&["250-x", "250 AUTH XOAUTH2"]);
        assert_eq!(
            select_auth_mechanism(&oauth_only),
            Err(Some(vec!["XOAUTH2".to_string()]))
        );
        let missing = reply(&["250-x", "250 SIZE 1"]);
        assert_eq!(select_auth_mechanism(&missing), Err(None));
    }

    #[test]
    fn data_write_timeout_scales_and_caps() {
        assert_eq!(data_write_timeout(0), SMTP_STEP_TIMEOUT);
        assert_eq!(data_write_timeout(160 * 1024), Duration::from_secs(40));
        assert_eq!(data_write_timeout(usize::MAX), Duration::from_secs(15 * 60));
    }

    #[test]
    fn smtp_body_normalizes_lines_and_dot_stuffs() {
        assert_eq!(
            encode_smtp_body("one\n.\r\n..three"),
            "one\r\n..\r\n...three\r\n"
        );
        assert_eq!(encode_smtp_body("one\n"), "one\r\n");
    }
}
