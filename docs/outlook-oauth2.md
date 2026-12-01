# Outlook / Hotmail 与 Microsoft 365 OAuth2 登录指南

Featherpost 内置 Microsoft OAuth2（`XOAUTH2`）支持，涵盖个人版 **Outlook / Hotmail / Live / MSN** 与 **Microsoft 365 工作或学校账户**（含企业/学校自定义域名）。所有 OAuth 令牌与刷新流程均在后台守护进程（`maild`）中完成，刷新令牌仅保存在系统凭据库（macOS Keychain），永不暴露给 WebView。

## 一键添加账户（Featherpost Studio）

1. 打开 **设置 → 账户 → 添加账户**。
2. 选择快捷预设：
   - **Outlook**：适用于 `@outlook.com`、`@hotmail.com`、`@live.com`、`@msn.com`（输入邮箱地址也会自动识别）。
     - IMAP：`outlook.office365.com:993`（TLS）
     - SMTP：`smtp-mail.outlook.com:587`（STARTTLS）
   - **Microsoft 365**：适用于使用自定义域名的工作或学校邮箱（例如 `alice@contoso.com`）。
     - IMAP：`outlook.office365.com:993`（TLS）
     - SMTP：`smtp.office365.com:587`（STARTTLS）
3. 点击 **使用 Microsoft 登录**，在系统浏览器中完成登录并同意 IMAP/SMTP 权限。
4. 授权回跳本机 `http://127.0.0.1:<随机端口>` 后，Featherpost 会自动填充/核对邮箱地址并探测收发信连接，确认通过后点击 **保存并连接**。

## Microsoft 365 组织禁用 SMTP AUTH 时的「仅收信」模式

部分 Microsoft 365 租户默认关闭了 SMTP AUTH 发信策略。探测时若 **IMAP 收信通过** 但 **SMTP 发信被组织策略拒绝**：

- 界面会明确提示原因并提供 **保存为仅收信** 按钮；
- 点击即可保留正常收信功能并完成保存；日后若管理员开启 SMTP AUTH，可随时在账户设置中重新勾选「启用发信」。

## 授权过期或被撤销时重新授权

若刷新令牌失效或被撤销，后台会立即暂停该账户的自动刷新与重试，在账户列表标记为「需要更新认证信息」。在账户行或编辑面板中点击 **使用 Microsoft 重新授权**，使用原 Microsoft 账户完成授权并保存即可恢复（系统会校验主体一致，拒绝静默换号）。

## 高级：自定义 Client ID 覆盖

Featherpost 默认使用内置公开桌面客户端 ID（`brand.toml` 中的 `outlook_oauth_client_id`，默认 `305437cf-d1e2-42da-bb81-ac6eb5c4aa87`）。企业自建应用注册或自编译场景可通过以下优先级覆盖（须为有效 UUID）：

1. **界面 / CLI 显式覆盖**：在账户向导中展开 **高级：自定义 Client ID** 填入 UUID，或 CLI 使用 `--client-id <uuid>`；
2. **环境变量**：`FEATHERPOST_OUTLOOK_CLIENT_ID`（按品牌前缀派生）；
3. **内置默认值**。

已保存账户会持久化绑定授权时解析到的 `client_id`，之后修改环境变量不会静默重绑旧账户的刷新令牌。

## CLI 添加示例

```sh
featherpostctl account add --oauth outlook
# 或指定工作/学校邮箱与自定义 Client ID：
featherpostctl account add --oauth outlook --email alice@contoso.com --client-id <your-uuid>
```
