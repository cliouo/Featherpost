use super::*;

fn request(params: Value) -> JsonRpcRequest {
    serde_json::from_value(
        json!({"jsonrpc":"2.0","id":1,"method":"stopManagedAgent","params":params}),
    )
    .unwrap()
}

#[tokio::test]
async fn only_user_ipc_can_request_a_managed_graceful_stop() {
    let ctx = Context::new();
    let control = Arc::new(crate::agent_control::ManagedAgentControl::default());
    ctx.provide(control.clone());
    for principal in [
        Principal::Plugin("some.plugin".into()),
        Principal::Frontend(maild_brand::BUNDLED_FRONTEND_ID.into()),
    ] {
        let mut auth = SessionAuth::new(RequestOrigin::UnixSocket);
        auth.principal.set(principal);
        let denied = dispatch_with_session(
            &ctx,
            RequestOrigin::UnixSocket,
            &mut auth,
            &request(json!({})),
        )
        .await;
        assert_eq!(denied.error.unwrap().code, METHOD_NOT_PERMITTED);
    }
    for origin in [RequestOrigin::Http, RequestOrigin::Stdio] {
        assert!(dispatch_with_origin(&ctx, origin, &request(json!({})))
            .await
            .error
            .is_some());
    }
    assert!(dispatch_with_origin(
        &ctx,
        RequestOrigin::UnixSocket,
        &request(json!({"pid":1234}))
    )
    .await
    .error
    .is_some());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), control.wait())
            .await
            .is_err()
    );
    let stopped = dispatch_with_origin(&ctx, RequestOrigin::UnixSocket, &request(json!({}))).await;
    assert_eq!(stopped.result.unwrap()["stopping"], true);
    tokio::time::timeout(Duration::from_secs(1), control.wait())
        .await
        .unwrap();
}

#[tokio::test]
async fn bare_daemons_do_not_offer_managed_stop() {
    let response = dispatch_with_origin(
        &Context::new(),
        RequestOrigin::UnixSocket,
        &request(json!({})),
    )
    .await;
    assert!(response
        .error
        .unwrap()
        .message
        .contains("platform Agent control"));
}

#[tokio::test]
async fn stop_request_pushes_agent_stopping_only_to_frontend_streams() {
    let ctx = Context::new();
    let control = Arc::new(crate::agent_control::ManagedAgentControl::default());
    ctx.provide(control.clone());

    let mut sessions = Vec::new();
    for principal in [
        Principal::Frontend(maild_brand::BUNDLED_FRONTEND_ID.into()),
        Principal::User,
        Principal::Plugin("some.plugin".into()),
    ] {
        let shared = SharedPrincipal::new();
        shared.set(principal.clone());
        let control = ControlLane::new();
        let guard = agent_stopping_listener(&ctx, control.clone(), shared);
        sessions.push((principal, control, guard));
    }

    let stopped = dispatch_with_origin(&ctx, RequestOrigin::UnixSocket, &request(json!({}))).await;
    assert_eq!(stopped.result.unwrap()["stopping"], true);

    for (principal, control, _guard) in &mut sessions {
        match principal {
            Principal::Frontend(_) => {
                let line = control.pop_next().expect("前端长连接应在停机前收到推送");
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(frame["jsonrpc"], "2.0");
                assert_eq!(frame["method"], "agent/stopping");
                assert_eq!(frame["params"], json!({}));
                assert!(frame.get("id").is_none());
            }
            _ => assert!(control.pop_next().is_none(), "{principal:?} 不应收到 agent/stopping"),
        }
    }
    tokio::time::timeout(Duration::from_secs(1), control.wait())
        .await
        .unwrap();
}

#[tokio::test]
async fn rejected_stop_requests_push_nothing() {
    let ctx = Context::new();
    ctx.provide(Arc::new(
        crate::agent_control::ManagedAgentControl::default(),
    ));
    let shared = SharedPrincipal::new();
    shared.set(Principal::Frontend(maild_brand::BUNDLED_FRONTEND_ID.into()));
    let control = ControlLane::new();
    let _guard = agent_stopping_listener(&ctx, control.clone(), shared);
    for origin in [RequestOrigin::Http, RequestOrigin::Stdio] {
        assert!(dispatch_with_origin(&ctx, origin, &request(json!({})))
            .await
            .error
            .is_some());
    }
    assert!(control.pop_next().is_none(), "被拒绝的停机请求不得通知前端");
}

/// 真实流会话：未认证（user）连接订阅了推送，但 `agent/stopping` 不会出现在它的流里。
#[tokio::test(flavor = "current_thread")]
async fn unauthenticated_streams_never_see_agent_stopping() {
    let ctx = Context::new();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server);
    let task = tokio::spawn(serve(ctx.clone(), BufReader::new(read), write));
    tokio::task::yield_now().await;

    ctx.emit_agent_stopping();
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "marker",
        crate::events::AccountStateKind::Online,
    ));
    let mut lines = BufReader::new(client).lines();
    let first = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
        .await
        .expect("推送应到达")
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(v["method"], "account/state", "user 会话不该收到停机推送: {first}");
    drop(lines);
    let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
}

/// 控制通道防丢压测（Phase 0'）：
/// 向慢读者的已认证前端流连续灌入 200 条 `MailFiltered` 洪峰（填满 32 槽数据队列并触发背压），
/// 紧接着发出 `AgentStopping` 与多轮 `AccountState` 变更；
/// 断言 `agent/stopping`、最新 `account/state` 100% 到达，且 `stream/lagged` 显式上报丢帧计数。
#[tokio::test(flavor = "current_thread")]
async fn control_lane_delivers_agent_stopping_and_latest_account_state_under_200_mail_burst() {
    let ctx = Context::new();
    let dir = tempfile::tempdir().unwrap();
    let bundle_dir = dir.path().join("bundle");
    let install_root = dir.path().join("frontends");
    std::fs::create_dir_all(&install_root).unwrap();
    let bundled = crate::recovery::tests::source_fixture(&bundle_dir);
    bundled.preinstall(&install_root).unwrap();
    let broker = Arc::new(
        crate::frontend::FrontendBroker::with_install_root(
            &crate::frontend::FrontendConfig::default(),
            Some(&install_root),
        )
        .unwrap(),
    );
    ctx.provide(broker);

    let seam = IdentitySeam::open(dir.path().join("plugin_auth.toml"));
    let frontend_id = maild_brand::BUNDLED_FRONTEND_ID;
    seam.reconcile(PluginKind::Frontend, &[frontend_id])
        .unwrap();
    let secret = seam.reveal(PluginKind::Frontend, frontend_id).unwrap();
    ctx.provide(seam);

    // 极小 duplex 缓冲模拟慢读者，迫使 32 槽数据队列在 200 条 MailFiltered 下真正满溢。
    let (client, server) = tokio::io::duplex(256);
    let (s_read, s_write) = tokio::io::split(server);
    let (c_read, mut c_write) = tokio::io::split(client);
    let task = tokio::spawn(serve_with_shutdown(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(s_read),
        s_write,
        std::future::pending::<()>(),
    ));

    // 先认证为 Frontend 主体（使 agent/stopping 生效）。
    let auth_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "authenticate",
        "params": { "token": secret }
    });
    c_write
        .write_all(format!("{auth_req}\n").as_bytes())
        .await
        .unwrap();
    c_write.flush().await.unwrap();

    let mut lines = BufReader::new(c_read).lines();
    let auth_resp = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .expect("auth 应答超时")
        .unwrap()
        .unwrap();
    let auth_val: Value = serde_json::from_str(&auth_resp).unwrap();
    assert!(
        auth_val.get("error").is_none(),
        "前端认证应成功: {auth_resp}"
    );

    // 慢读者暂不读取：连续灌入 200 条 MailFiltered 洪峰。
    for i in 0..200_u32 {
        ctx.emit::<MailFiltered>(MailMessage {
            account: "burst-acc".into(),
            uid: i.to_string(),
            sender: "sender@example.test".into(),
            subject: format!("Burst message #{i}"),
            body: "x".repeat(512),
            ..Default::default()
        });
    }
    // 紧接着发出关键控制事件：停机信号 + 多次账户状态跃迁（最新态为 Online）。
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "burst-acc",
        crate::events::AccountStateKind::Connecting,
    ));
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "burst-acc",
        crate::events::AccountStateKind::Offline,
    ));
    ctx.emit_agent_stopping();
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "burst-acc",
        crate::events::AccountStateKind::Online,
    ));

    // 现在开始消费流：等待所有已排队的通知到达。
    // Phase 3'B（P1-12）：Frontend 连接不再走 32 槽 `message/received` 数据道，而是把
    // 200 条 MailFiltered 合并成轻量 `{scope, account, folder, rev}` 的 `mailbox/changed` 控制帧。
    let mut saw_stopping = false;
    let mut last_account_state: Option<String> = None;
    let mut mailbox_changed_count: u64 = 0;
    let mut message_received_count: u64 = 0;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if saw_stopping && last_account_state.as_deref() == Some("online") && mailbox_changed_count > 0 {
            break;
        }
        match tokio::time::timeout(Duration::from_millis(300), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let frame: Value = serde_json::from_str(&line).unwrap();
                match frame.get("method").and_then(Value::as_str) {
                    Some("agent/stopping") => saw_stopping = true,
                    Some("account/state") => {
                        if frame["params"]["account"] == "burst-acc" {
                            last_account_state = frame["params"]["state"]
                                .as_str()
                                .map(str::to_string);
                        }
                    }
                    Some("mailbox/changed") => {
                        if frame["params"]["account"] == "burst-acc" {
                            mailbox_changed_count += 1;
                        }
                    }
                    Some("message/received") => {
                        message_received_count += 1;
                    }
                    _ => {}
                }
            }
            _ => break,
        }
    }

    assert!(saw_stopping, "200 条邮件洪峰下 agent/stopping 必须 100% 到达");
    assert_eq!(
        last_account_state.as_deref(),
        Some("online"),
        "200 条邮件洪峰下最新 account/state 必须 100% 到达"
    );
    assert!(
        (1..=4).contains(&mailbox_changed_count),
        "200 条同账户邮件洪峰对前端应合并为极少量 mailbox/changed，实际收到 {mailbox_changed_count}"
    );
    assert_eq!(
        message_received_count, 0,
        "前端连接不应再收到 64 KiB message/received 推送洪峰"
    );

    drop(lines);
    drop(c_write);
    let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
}

/// Phase 0' 数据道背压回归守护（配合 Phase 3'B）：非前端（User/CLI/外部插件）连接仍走
/// 32 槽 `message/received` 数据推送道，慢读者满溢时必须通过 `stream/lagged` 显式上报，
/// 且最新 `account/state` 仍由控制道 100% 送达。
#[tokio::test(flavor = "current_thread")]
async fn data_lane_reports_stream_lagged_under_200_mail_burst_for_user_connection() {
    let ctx = Context::new();
    let (client, server) = tokio::io::duplex(256);
    let (s_read, s_write) = tokio::io::split(server);
    let (c_read, mut c_write) = tokio::io::split(client);
    let task = tokio::spawn(serve_with_shutdown(
        ctx.clone(),
        RequestOrigin::UnixSocket,
        BufReader::new(s_read),
        s_write,
        std::future::pending::<()>(),
    ));
    let mut lines = BufReader::new(c_read).lines();

    // Phase 1c：同用户本地流式连接首帧完成前处于 `PendingAuth` 门控态；发送非认证首帧 `whoami`
    // 确认走 `User` 路径后，常规 `message/received` 与 `account/state` 推送立即激活。
    let whoami_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "whoami",
        "params": {}
    });
    c_write
        .write_all(format!("{whoami_req}\n").as_bytes())
        .await
        .unwrap();
    c_write.flush().await.unwrap();
    let whoami_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .expect("whoami 应答超时")
        .unwrap()
        .unwrap();
    let whoami_val: Value = serde_json::from_str(&whoami_line).unwrap();
    assert_eq!(whoami_val["result"]["principal"], "user");

    for i in 0..200_u32 {
        ctx.emit::<MailFiltered>(MailMessage {
            account: "burst-acc".into(),
            uid: i.to_string(),
            sender: "sender@example.test".into(),
            subject: format!("Burst message #{i}"),
            body: "x".repeat(512),
            ..Default::default()
        });
    }
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "burst-acc",
        crate::events::AccountStateKind::Connecting,
    ));
    ctx.emit::<AccountState>(AccountStateInfo::plain(
        "burst-acc",
        crate::events::AccountStateKind::Online,
    ));

    let mut last_account_state: Option<String> = None;
    let mut lagged_dropped: u64 = 0;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if last_account_state.as_deref() == Some("online") && lagged_dropped > 0 {
            break;
        }
        match tokio::time::timeout(Duration::from_millis(300), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let frame: Value = serde_json::from_str(&line).unwrap();
                match frame.get("method").and_then(Value::as_str) {
                    Some("account/state") => {
                        if frame["params"]["account"] == "burst-acc" {
                            last_account_state = frame["params"]["state"]
                                .as_str()
                                .map(str::to_string);
                        }
                    }
                    Some("stream/lagged") => {
                        lagged_dropped += frame["params"]["dropped"].as_u64().unwrap_or(0);
                    }
                    _ => {}
                }
            }
            _ => break,
        }
    }

    assert_eq!(
        last_account_state.as_deref(),
        Some("online"),
        "200 条邮件洪峰下最新 account/state 必须 100% 到达"
    );
    assert!(
        lagged_dropped > 0,
        "数据通道背压丢帧应通过 stream/lagged 显式上报"
    );

    drop(lines);
    drop(c_write);
    let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
}
