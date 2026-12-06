use crate::{
    AppState,
    admin::AdminSettings,
    admin::{FILE_TYPE_KEYS, file_type_label},
    auth::LinkSigner,
    config::Config,
    store::{AccessSummary, FileEntry, FileIndex, make_hash},
};
use anyhow::{Context, Result};
use reqwest::Client as HttpClient;
use serde::Deserialize;
use std::{time::Duration, time::SystemTime, time::UNIX_EPOCH};
use tokio::time::sleep;
use tracing::{info, warn};

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Update {
    update_id: i64,
    message: Option<IncomingMessage>,
    callback_query: Option<CallbackQuery>,
}

#[derive(Debug, Deserialize)]
struct CallbackQuery {
    id: String,
    from: TgUser,
    message: Option<CallbackMessage>,
    data: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CallbackMessage {
    message_id: i32,
    chat: TgChat,
}

#[derive(Debug, Deserialize)]
struct IncomingMessage {
    message_id: i32,
    from: Option<TgUser>,
    chat: TgChat,
    text: Option<String>,
    document: Option<TgFile>,
    video: Option<TgFile>,
    audio: Option<TgFile>,
    animation: Option<TgFile>,
    video_note: Option<TgFile>,
    voice: Option<TgFile>,
    sticker: Option<TgFile>,
    photo: Option<Vec<TgPhoto>>,
}

#[derive(Debug, Deserialize)]
struct TgUser {
    id: i64,
    first_name: Option<String>,
    username: Option<String>,
}
#[derive(Debug, Deserialize)]
struct TgChat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}
#[derive(Debug, Deserialize)]
struct TgBot {
    id: i64,
}
#[derive(Debug, Deserialize)]
struct TgChatMember {
    status: String,
    #[serde(default)]
    can_invite_users: Option<bool>,
    #[serde(default)]
    can_promote_members: Option<bool>,
}
#[derive(Debug, Deserialize)]
struct InviteLink {
    invite_link: String,
}
#[derive(Debug, Deserialize, Clone)]
struct TgPhoto {
    file_id: String,
    file_unique_id: String,
    width: u32,
    height: u32,
    file_size: Option<u64>,
}
#[derive(Debug, Deserialize, Clone)]
struct TgFile {
    file_id: String,
    file_unique_id: String,
    file_name: Option<String>,
    mime_type: Option<String>,
    file_size: Option<u64>,
}
#[derive(Debug, Deserialize)]
struct SentMessage {
    message_id: i32,
}
#[derive(Debug, Deserialize)]
struct FilePath {
    file_size: Option<u64>,
}

/// 用户身份分级。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Admin,
    Authorized,
    Regular,
}

impl Role {
    fn title(self) -> &'static str {
        match self {
            Role::Admin => "管理员",
            Role::Authorized => "授权用户",
            Role::Regular => "普通用户",
        }
    }
}

pub async fn cleanup_expired_archives(
    index: &FileIndex,
    config: &Config,
    now: i64,
) -> Result<(usize, usize)> {
    let expired = index.expired_entries(now).await;
    if expired.is_empty() {
        return Ok((0, 0));
    }
    let http = HttpClient::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut archives_deleted = 0;
    for entry in &expired {
        if entry.channel_message_id <= 0 {
            continue;
        }
        let payload = serde_json::json!({
            "chat_id": config.log_channel,
            "message_id": entry.channel_message_id,
        });
        match bot_api_call::<bool>(&http, config, "deleteMessage", &payload).await {
            Ok(true) => archives_deleted += 1,
            Ok(false) => warn!(token = %entry.token, "Telegram 未删除过期归档消息"),
            Err(error) => {
                warn!(%error, token = %entry.token, "删除过期归档消息失败，将继续清理索引")
            }
        }
    }
    let entries_removed = index.cleanup_expired_entries(now).await?;
    Ok((entries_removed, archives_deleted))
}

async fn add_download_worker(http: &HttpClient, state: &AppState, token: &str) -> Result<i64> {
    let token = token.trim();
    let bot_id = crate::download_bots::token_bot_id(token)?;
    let verified = verify_bot_token(http, token).await?;
    anyhow::ensure!(verified.id == bot_id, "分流机器人令牌身份不匹配");
    let worker_id = state.download_bots.add_worker(token).await?;
    anyhow::ensure!(worker_id == bot_id, "分流机器人身份核验失败");
    if let Err(error) = state
        .admin
        .upsert_download_bot(crate::admin::ManagedDownloadBot {
            bot_id,
            token: token.to_owned(),
            target_chat_id: None,
        })
        .await
    {
        let _ = state.download_bots.remove_worker(bot_id).await;
        return Err(error);
    }
    Ok(bot_id)
}

async fn verify_bot_token(http: &HttpClient, token: &str) -> Result<TgBot> {
    let response = http
        .post(api_url(token, "getMe"))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram Bot 身份验证请求失败"))?;
    if !response.status().is_success() {
        anyhow::bail!("Telegram Bot 身份验证请求失败");
    }
    let payload: ApiResponse<TgBot> = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram Bot 身份验证响应无效"))?;
    anyhow::ensure!(payload.ok, "Telegram Bot 令牌无效或已撤销");
    payload
        .result
        .context("Telegram Bot 身份验证缺少机器人资料")
}

async fn create_worker_invite(
    http: &HttpClient,
    state: &AppState,
    bot_id: i64,
    chat_id: i64,
) -> Result<String> {
    let settings = state.admin.snapshot().await;
    let worker = settings
        .download_bots
        .iter()
        .find(|bot| bot.bot_id == bot_id)
        .context("未找到此分流机器人")?;
    let child = verify_bot_token(http, &worker.token).await?;
    anyhow::ensure!(child.id == bot_id, "分流机器人令牌身份不匹配");
    let main_bot_id = crate::download_bots::token_bot_id(&state.config.bot_token)?;
    let member: TgChatMember = bot_api_call(
        http,
        &state.config,
        "getChatMember",
        &serde_json::json!({"chat_id": chat_id, "user_id": main_bot_id}),
    )
    .await?;
    anyhow::ensure!(
        member.status == "creator" || member.can_invite_users.unwrap_or(false),
        "主 Bot 需要该目标的邀请用户权限"
    );
    let invite: InviteLink = bot_api_call(
        http,
        &state.config,
        "createChatInviteLink",
        &serde_json::json!({"chat_id": chat_id, "creates_join_request": false}),
    )
    .await?;
    state
        .admin
        .upsert_download_bot(crate::admin::ManagedDownloadBot {
            bot_id,
            token: worker.token.clone(),
            target_chat_id: Some(chat_id),
        })
        .await?;
    Ok(format!(
        "邀请链接：{}\n请由群组/频道管理者将 Bot ID {bot_id} 加入目标，并在其加入后点击‘提升管理员’。目标 chat_id：<code>{chat_id}</code>。机器人无法代替成员点击加入链接。",
        escape_html(&invite.invite_link)
    ))
}

async fn promote_download_worker(
    http: &HttpClient,
    state: &AppState,
    bot_id: i64,
    chat_id: i64,
) -> Result<()> {
    let settings = state.admin.snapshot().await;
    let worker = settings
        .download_bots
        .iter()
        .find(|bot| bot.bot_id == bot_id)
        .context("未找到分流机器人")?;
    anyhow::ensure!(
        worker.target_chat_id == Some(chat_id),
        "该群组/频道尚未与分流机器人完成邀请关联"
    );
    let child = verify_bot_token(http, &worker.token).await?;
    anyhow::ensure!(child.id == bot_id, "分流机器人令牌身份不匹配");
    let main_bot_id = crate::download_bots::token_bot_id(&state.config.bot_token)?;
    let main_member: TgChatMember = bot_api_call(
        http,
        &state.config,
        "getChatMember",
        &serde_json::json!({"chat_id": chat_id, "user_id": main_bot_id}),
    )
    .await?;
    anyhow::ensure!(
        main_member.status == "creator" || main_member.can_promote_members.unwrap_or(false),
        "主 Bot 需要该目标的提升管理员权限"
    );
    let member: TgChatMember = bot_api_call(
        http,
        &state.config,
        "getChatMember",
        &serde_json::json!({"chat_id": chat_id, "user_id": child.id}),
    )
    .await?;
    anyhow::ensure!(
        member.status != "left" && member.status != "kicked",
        "分流机器人尚未加入目标群组/频道"
    );
    let grant = serde_json::json!({
        "chat_id": chat_id,
        "user_id": child.id,
        "can_manage_chat": true,
        "can_post_messages": true,
        "can_invite_users": true,
    });
    bot_api_call::<bool>(http, &state.config, "promoteChatMember", &grant).await?;
    let verified: TgChatMember = bot_api_call(
        http,
        &state.config,
        "getChatMember",
        &serde_json::json!({"chat_id": chat_id, "user_id": child.id}),
    )
    .await?;
    anyhow::ensure!(
        verified.status == "administrator" || verified.status == "creator",
        "Telegram 未确认管理员权限"
    );
    Ok(())
}

pub async fn poll(state: AppState) -> Result<()> {
    let http = HttpClient::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let token = state.config.bot_token.clone();
    let mut offset = 0i64;
    let mut backoff = 1u64;
    loop {
        let response = http
            .get(api_url(&token, "getUpdates"))
            .query(&[("offset", offset), ("timeout", 50)])
            .timeout(Duration::from_secs(65))
            .send()
            .await;
        let updates: ApiResponse<Vec<Update>> = match response {
            Ok(response) => match response.error_for_status() {
                Ok(ok) => match ok.json().await {
                    Ok(body) => body,
                    Err(error) => {
                        warn!(%error, "解析 getUpdates 响应失败");
                        sleep(Duration::from_secs(backoff)).await;
                        backoff = (backoff * 2).min(30);
                        continue;
                    }
                },
                Err(error) => {
                    warn!(%error, "getUpdates HTTP 请求失败");
                    sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(30);
                    continue;
                }
            },
            Err(error) => {
                warn!(%error, "发送 getUpdates 请求失败");
                sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
                continue;
            }
        };
        if !updates.ok {
            warn!(reason = %updates.description.as_deref().unwrap_or("未知错误"), "Telegram getUpdates 接口返回错误");
            sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(30);
            continue;
        }
        backoff = 1;
        for update in updates.result.unwrap_or_default() {
            offset = offset.max(update.update_id + 1);
            if let Some(callback) = update.callback_query
                && let Err(error) = process_callback(&http, &state, callback).await
            {
                warn!(%error, "处理按钮回调失败");
            }
            if let Some(message) = update.message
                && let Err(error) = process_message(&http, &state, &message).await
            {
                warn!(%error, message_id = message.message_id, "处理收到的消息失败");
            }
        }
    }
}

// ==================== 身份与命令 ====================

async fn role_of(state: &AppState, user_id: i64) -> Role {
    if state.config.admin_ids.contains(&user_id) {
        return Role::Admin;
    }
    if state.auth.is_authorized(user_id).await {
        return Role::Authorized;
    }
    Role::Regular
}

/// 处理四个文本命令入口：/start /help /admin /info。返回 true 表示已消费。
async fn handle_command(
    http: &HttpClient,
    state: &AppState,
    message: &IncomingMessage,
    command: &str,
    user_id: i64,
) -> Result<bool> {
    match command {
        "/start" => {
            let role = role_of(state, user_id).await;
            send_start_panel(http, state, message.chat.id, role).await?;
            Ok(true)
        }
        "/help" => {
            send_html_with_keyboard(
                http,
                &state.config,
                message.chat.id,
                HELP_TEXT,
                help_keyboard(),
            )
            .await?;
            Ok(true)
        }
        "/info" => {
            let text = info_text(state, message.from.as_ref(), user_id).await;
            send_html_with_keyboard(http, &state.config, message.chat.id, &text, info_keyboard())
                .await?;
            Ok(true)
        }
        "/admin" => {
            if role_of(state, user_id).await == Role::Admin {
                send_admin_menu(http, state, message.chat.id).await?;
            } else {
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    "该命令仅限管理员使用，请通过 /start 查看可用功能。",
                )
                .await?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// 处理管理员对话式输入（授权/取消），返回 true 表示已消费。
async fn handle_pending_input(
    http: &HttpClient,
    state: &AppState,
    message: &IncomingMessage,
    user_id: i64,
) -> Result<bool> {
    let pending = {
        let map = state.pending.read().await;
        map.get(&user_id).cloned()
    };
    let Some(pending) = pending else {
        return Ok(false);
    };
    // 管理变更和凭据输入只允许管理员在私聊中发起，避免把令牌或设置写入群聊。
    if matches!(
        pending,
        crate::PendingInput::Setting(_)
            | crate::PendingInput::AddDownloadBot
            | crate::PendingInput::SetWorkerTargetChat(_)
            | crate::PendingInput::RemoveDownloadBot
            | crate::PendingInput::LinkAccess
            | crate::PendingInput::LinkRevoke
            | crate::PendingInput::LinkRestore
    ) && message.chat.kind != "private"
    {
        state.pending.write().await.remove(&user_id);
        send_text(
            http,
            &state.config,
            message.chat.id,
            "管理输入仅可在与主 Bot 的私聊中完成，流程已清除。",
        )
        .await?;
        return Ok(true);
    }
    let text = message.text.as_deref().unwrap_or("").trim();
    if text.is_empty() {
        return Ok(false);
    }
    // 输入 quit 取消当前输入流程
    if text.eq_ignore_ascii_case("quit") || text.eq_ignore_ascii_case("cancel") {
        state.pending.write().await.remove(&user_id);
        send_text(http, &state.config, message.chat.id, "已取消输入。").await?;
        return Ok(true);
    }
    match pending.clone() {
        crate::PendingInput::Setting(key) => {
            match state.admin.update_runtime_value(&key, text).await {
                Ok(_) => {
                    send_text(
                        http,
                        &state.config,
                        message.chat.id,
                        "设置已持久化并即时生效。",
                    )
                    .await?
                }
                Err(error) => {
                    send_text(
                        http,
                        &state.config,
                        message.chat.id,
                        &format!("设置未保存：{}", escape_html(&error.to_string())),
                    )
                    .await?
                }
            }
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        crate::PendingInput::AddDownloadBot => {
            match add_download_worker(http, state, text).await {
                Ok(bot_id) => send_text(http, &state.config, message.chat.id, &format!("分流 Bot {bot_id} 已添加到媒体工作池。接着在面板为它生成目标邀请链接。令牌已保存在管理员设置文件中，不会回显。")).await?,
                Err(error) => send_text(http, &state.config, message.chat.id, &format!("添加失败：{}", escape_html(&error.to_string()))).await?,
            }
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        crate::PendingInput::SetWorkerTargetChat(bot_id) => {
            let Ok(chat_id) = text.parse::<i64>() else {
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    "chat_id 应为数字；发送 quit 取消。",
                )
                .await?;
                return Ok(true);
            };
            match create_worker_invite(http, state, bot_id, chat_id).await {
                Ok(invite) => send_html(http, &state.config, message.chat.id, &invite).await?,
                Err(error) => {
                    send_text(
                        http,
                        &state.config,
                        message.chat.id,
                        &format!("创建邀请失败：{}", escape_html(&error.to_string())),
                    )
                    .await?
                }
            }
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        crate::PendingInput::RemoveDownloadBot => {
            let Ok(bot_id) = text.parse::<i64>() else {
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    "请输入数字形式的 Bot ID。",
                )
                .await?;
                return Ok(true);
            };
            let main_id = crate::download_bots::token_bot_id(&state.config.bot_token)?;
            if bot_id == main_id {
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    "主 Bot 是唯一更新与归档入口，不能从工作池移除。",
                )
                .await?;
            } else {
                let _ = state.download_bots.remove_worker(bot_id).await?;
                let _ = state.admin.remove_download_bot(bot_id).await?;
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    &format!(
                        "分流 Bot {bot_id} 已停用并从池中移除；正在进行的传输完成后释放会话。"
                    ),
                )
                .await?;
            }
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        crate::PendingInput::LinkAccess => {
            let reply = match state.index.lookup(text).await {
                Some(entry) => file_access_text(&entry),
                None => "未找到对应文件链接。".to_owned(),
            };
            send_html(http, &state.config, message.chat.id, &reply).await?;
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        crate::PendingInput::LinkRevoke | crate::PendingInput::LinkRestore => {
            let revoked = matches!(pending, crate::PendingInput::LinkRevoke);
            let updated = state.index.set_revoked(text, revoked, unix_now()).await?;
            let reply = match updated {
                Some(entry) if revoked => format!(
                    "链接已撤销：<code>{}</code>\n文件：<code>{}</code>\n后续请求返回 HTTP 410。",
                    escape_html(text),
                    escape_html(&entry.file_name),
                ),
                Some(entry) => format!(
                    "链接已恢复：<code>{}</code>\n文件：<code>{}</code>\n如果文件已过期，仍需按过期策略处理。",
                    escape_html(text),
                    escape_html(&entry.file_name),
                ),
                None => "未找到对应文件链接。".to_owned(),
            };
            send_html(http, &state.config, message.chat.id, &reply).await?;
            state.pending.write().await.remove(&user_id);
            return Ok(true);
        }
        _ => {}
    }
    let mut parts = text.split_whitespace();
    let Ok(target_id) = parts.next().unwrap_or_default().parse::<i64>() else {
        send_text(
            http,
            &state.config,
            message.chat.id,
            "请输入数字形式的用户 ID，或输入 quit 取消。",
        )
        .await?;
        return Ok(true);
    };
    match pending {
        crate::PendingInput::Authorize => {
            let duration = parts.next().and_then(parse_duration);
            let grant = state.auth.authorize(target_id, duration).await?;
            send_text(
                http,
                &state.config,
                message.chat.id,
                &format!("已授权用户 {target_id}：{}", grant.label()),
            )
            .await?;
        }
        crate::PendingInput::Revoke => {
            let removed = state.auth.revoke(target_id).await?;
            send_text(
                http,
                &state.config,
                message.chat.id,
                &format!(
                    "已取消用户 {target_id} 的授权{}。",
                    if removed { "" } else { "（原本未授权）" }
                ),
            )
            .await?;
        }
        _ => return Ok(true),
    }
    state.pending.write().await.remove(&user_id);
    Ok(true)
}

// ==================== 回调处理 ====================

async fn process_callback(
    http: &HttpClient,
    state: &AppState,
    callback: CallbackQuery,
) -> Result<()> {
    let user_id = callback.from.id;
    let role = role_of(state, user_id).await;
    let raw = callback.data.as_deref().unwrap_or_default();
    // 所有内联按钮的 callback_data 都以 admin: 开头，统一剥离后交给下游处理
    let action = strip_action_prefix(raw);

    // 通用操作：无权限要求
    if action == "noop" {
        answer_callback(http, state, &callback.id, "当前参数值", false).await?;
        return Ok(());
    }
    if action == "close" {
        answer_callback(http, state, &callback.id, "面板已关闭", false).await?;
        if let Some(message) = callback.message {
            delete_message(http, state, message.chat.id, message.message_id).await?;
        }
        return Ok(());
    }

    // 导航：回主菜单（按身份）、帮助、个人信息
    if matches!(action, "nav:home" | "nav:help" | "nav:info") {
        let (text, markup) = match action {
            "nav:home" => start_panel(state, role).await,
            "nav:help" => (HELP_TEXT.to_owned(), help_keyboard()),
            _ => (
                info_text(state, Some(&callback.from), user_id).await,
                info_keyboard(),
            ),
        };
        edit_panel(http, state, &callback, text, markup).await?;
        return Ok(());
    }

    if role != Role::Admin {
        answer_callback(http, state, &callback.id, "此操作仅限管理员使用", true).await?;
        return Ok(());
    }

    if let Some(message) = &callback.message
        && message.chat.kind != "private"
    {
        answer_callback(
            http,
            state,
            &callback.id,
            "管理操作请在与主 Bot 的私聊面板中完成",
            true,
        )
        .await?;
        return Ok(());
    }
    if callback.message.is_none() {
        answer_callback(
            http,
            state,
            &callback.id,
            "请从私聊管理员面板发起此操作",
            true,
        )
        .await?;
        return Ok(());
    }
    // 管理员：进入二级菜单
    if let Some(menu) = action.strip_prefix("menu:") {
        let (text, markup) = match menu {
            "performance" => performance_panel(state).await,
            "types" => types_panel(state).await,
            "auth" => auth_panel(state).await,
            "service" => service_panel(state).await,
            "bots" => download_bots_panel(state).await,
            "runtime" => runtime_panel(state).await,
            "security" => security_panel(state).await,
            "links" => link_panel(state).await,
            "admin" => admin_panel(state).await,
            _ => admin_panel(state).await,
        };
        edit_panel(http, state, &callback, text, markup).await?;
        return Ok(());
    }

    if let Some(key) = action.strip_prefix("runtime:") {
        state
            .pending
            .write()
            .await
            .insert(user_id, crate::PendingInput::Setting(key.to_owned()));
        answer_callback(http, state, &callback.id, "请发送新的数值", false).await?;
        send_text(
            http,
            &state.config,
            callback.message.map(|m| m.chat.id).unwrap_or(user_id),
            "发送新的设置值；发送 quit 取消。保存后立即生效。",
        )
        .await?;
        return Ok(());
    }
    if let Some(key) = action.strip_prefix("toggle:") {
        let current = state.admin.snapshot().await;
        let raw = match key {
            "bind_user" => (!current.signing_bind_user).to_string(),
            "legacy_links" => (!current.allow_legacy_links).to_string(),
            _ => {
                answer_callback(http, state, &callback.id, "未知设置", true).await?;
                return Ok(());
            }
        };
        match state.admin.update_runtime_value(key, &raw).await {
            Ok(_) => answer_callback(http, state, &callback.id, "设置已更新", false).await?,
            Err(error) => {
                answer_callback(
                    http,
                    state,
                    &callback.id,
                    &format!("更新失败：{error}"),
                    true,
                )
                .await?
            }
        }
        let (text, markup) = security_panel(state).await;
        edit_panel(http, state, &callback, text, markup).await?;
        return Ok(());
    }
    if let Some(rest) = action.strip_prefix("bots:") {
        let mut parts = rest.split(':');
        match (parts.next(), parts.next()) {
            (Some("invite"), Some(bot_id)) => {
                let bot_id = bot_id.parse::<i64>().context("Bot ID 无效")?;
                state
                    .pending
                    .write()
                    .await
                    .insert(user_id, crate::PendingInput::SetWorkerTargetChat(bot_id));
                answer_callback(
                    http,
                    state,
                    &callback.id,
                    "请发送目标群组/频道 chat_id",
                    false,
                )
                .await?;
                send_text(http, &state.config, callback.message.map(|m|m.chat.id).unwrap_or(user_id), "发送目标群组/频道的数字 chat_id。主 Bot 必须已是目标管理员；随后会生成邀请链接。发送 quit 取消。").await?;
            }
            (Some("promote"), Some(bot_id)) => {
                let bot_id = bot_id.parse::<i64>().context("Bot ID 无效")?;
                let settings = state.admin.snapshot().await;
                let target = settings
                    .download_bots
                    .iter()
                    .find(|bot| bot.bot_id == bot_id)
                    .and_then(|bot| bot.target_chat_id)
                    .context("请先为该 Bot 生成并设置目标邀请")?;
                match promote_download_worker(http, state, bot_id, target).await {
                    Ok(()) => {
                        answer_callback(
                            http,
                            state,
                            &callback.id,
                            "Telegram 已确认该 Bot 为管理员",
                            false,
                        )
                        .await?
                    }
                    Err(error) => {
                        answer_callback(
                            http,
                            state,
                            &callback.id,
                            &format!("提升失败：{error}"),
                            true,
                        )
                        .await?
                    }
                }
                let (text, markup) = download_bots_panel(state).await;
                edit_panel(http, state, &callback, text, markup).await?;
            }
            (Some("remove"), Some(bot_id)) => {
                let bot_id = bot_id.parse::<i64>().context("Bot ID 无效")?;
                let main_id = crate::download_bots::token_bot_id(&state.config.bot_token)?;
                anyhow::ensure!(bot_id != main_id, "主 Bot 是唯一更新与归档入口，不可删除");
                let _ = state.download_bots.remove_worker(bot_id).await?;
                state.admin.remove_download_bot(bot_id).await?;
                answer_callback(
                    http,
                    state,
                    &callback.id,
                    "分流 Bot 已停用并从活动池移除；正在进行的传输会完成。",
                    false,
                )
                .await?;
                let (text, markup) = download_bots_panel(state).await;
                edit_panel(http, state, &callback, text, markup).await?;
            }
            _ => answer_callback(http, state, &callback.id, "无效的分流 Bot 操作", true).await?,
        }
        return Ok(());
    }

    // 管理员：对话式输入
    if matches!(
        action,
        "input:authorize"
            | "input:revoke"
            | "input:worker_add"
            | "input:worker_remove"
            | "input:link_access"
            | "input:link_revoke"
            | "input:link_restore"
    ) {
        let pending = match action {
            "input:authorize" => crate::PendingInput::Authorize,
            "input:revoke" => crate::PendingInput::Revoke,
            "input:worker_add" => crate::PendingInput::AddDownloadBot,
            "input:link_access" => crate::PendingInput::LinkAccess,
            "input:link_revoke" => crate::PendingInput::LinkRevoke,
            "input:link_restore" => crate::PendingInput::LinkRestore,
            _ => crate::PendingInput::RemoveDownloadBot,
        };
        state.pending.write().await.insert(user_id, pending);
        let prompt = match action {
            "input:authorize" => "请发送用户 ID；授权可附时长，如 123456 7d。",
            "input:revoke" => "请发送要取消授权的用户 ID。",
            "input:worker_add" => {
                "请发送分流 BotFather token。令牌会存入管理员设置文件，不会回显或写入日志。"
            }
            "input:link_access" => "请发送文件链接 token，查看访问摘要。",
            "input:link_revoke" => "请发送文件链接 token，撤销后请求会返回 HTTP 410。",
            "input:link_restore" => "请发送文件链接 token，恢复被撤销的链接。",
            _ => "请发送要删除的分流 Bot 数字 ID。",
        };
        answer_callback(
            http,
            state,
            &callback.id,
            "请查看私聊消息中的输入提示",
            false,
        )
        .await?;
        send_text(
            http,
            &state.config,
            callback
                .message
                .as_ref()
                .map(|m| m.chat.id)
                .unwrap_or(user_id),
            prompt,
        )
        .await?;
        return Ok(());
    }

    // 管理员：查看授权列表
    if action == "auth:list" {
        let (text, markup) = auth_list_panel(state).await;
        edit_panel(http, state, &callback, text, markup).await?;
        return Ok(());
    }

    // 管理员：用户授权详情
    if let Some(id) = action.strip_prefix("user:") {
        match id.parse::<i64>() {
            Ok(user_id) => {
                let (text, markup) = user_detail_panel(state, user_id).await;
                edit_panel(http, state, &callback, text, markup).await?;
            }
            Err(_) => {
                answer_callback(http, state, &callback.id, "用户 ID 无效", true).await?;
            }
        }
        return Ok(());
    }

    // 管理员：为指定用户追加时长
    if let Some(rest) = action.strip_prefix("extend:") {
        let mut parts = rest.split(':');
        let user_id = parts.next().and_then(|v| v.parse::<i64>().ok());
        let seconds = parts.next().and_then(|v| v.parse::<i64>().ok());
        if let (Some(user_id), Some(seconds)) = (user_id, seconds) {
            match state.auth.extend(user_id, seconds).await {
                Ok(grant) => {
                    answer_callback(
                        http,
                        state,
                        &callback.id,
                        &format!("已延长至 {}", grant.label()),
                        false,
                    )
                    .await?;
                    let (text, markup) = user_detail_panel(state, user_id).await;
                    edit_panel(http, state, &callback, text, markup).await?;
                }
                Err(error) => {
                    answer_callback(
                        http,
                        state,
                        &callback.id,
                        &format!("延长失败：{error}"),
                        true,
                    )
                    .await?;
                }
            }
        } else {
            answer_callback(http, state, &callback.id, "参数无效", true).await?;
        }
        return Ok(());
    }

    // 管理员：设为永久授权
    if let Some(id) = action.strip_prefix("forever:") {
        if let Ok(user_id) = id.parse::<i64>() {
            match state.auth.authorize(user_id, None).await {
                Ok(_) => {
                    answer_callback(http, state, &callback.id, "已设为永久授权", false).await?;
                    let (text, markup) = user_detail_panel(state, user_id).await;
                    edit_panel(http, state, &callback, text, markup).await?;
                }
                Err(error) => {
                    answer_callback(
                        http,
                        state,
                        &callback.id,
                        &format!("操作失败：{error}"),
                        true,
                    )
                    .await?;
                }
            }
        } else {
            answer_callback(http, state, &callback.id, "用户 ID 无效", true).await?;
        }
        return Ok(());
    }

    // 管理员：删除指定用户授权
    if let Some(id) = action.strip_prefix("remove:") {
        if let Ok(user_id) = id.parse::<i64>() {
            match state.auth.revoke(user_id).await {
                Ok(removed) => {
                    answer_callback(
                        http,
                        state,
                        &callback.id,
                        if removed {
                            "已删除授权"
                        } else {
                            "该用户本无授权"
                        },
                        false,
                    )
                    .await?;
                    let (text, markup) = auth_list_panel(state).await;
                    edit_panel(http, state, &callback, text, markup).await?;
                }
                Err(error) => {
                    answer_callback(
                        http,
                        state,
                        &callback.id,
                        &format!("删除失败：{error}"),
                        true,
                    )
                    .await?;
                }
            }
        } else {
            answer_callback(http, state, &callback.id, "用户 ID 无效", true).await?;
        }
        return Ok(());
    }

    // 管理员：白名单开关（即时生效）
    if action == "whitelist:toggle" {
        let enabled = state.auth.toggle_whitelist().await?;
        answer_callback(
            http,
            state,
            &callback.id,
            if enabled {
                "已开启白名单模式"
            } else {
                "已关闭白名单模式"
            },
            false,
        )
        .await?;
        let (text, markup) = auth_panel(state).await;
        edit_panel(http, state, &callback, text, markup).await?;
        return Ok(());
    }

    // 管理员：修改设置项
    let settings = match state.admin.update(action).await {
        Ok(settings) => settings,
        Err(error) => {
            answer_callback(
                http,
                state,
                &callback.id,
                &format!("操作失败：{error}"),
                true,
            )
            .await?;
            return Ok(());
        }
    };
    answer_callback(http, state, &callback.id, "设置已保存", false).await?;
    // 根据当前动作刷新对应的二级菜单
    let (text, markup) = if action.starts_with("type:") {
        types_panel(state).await
    } else if action.starts_with("concurrency:")
        || action.starts_with("timeout:")
        || action.starts_with("retry:")
        || action.starts_with("chunk:")
        || action == "tune"
        || action == "reset"
    {
        performance_panel_with(state, &settings).await
    } else if matches!(action, "pause" | "uploads" | "stream" | "download") {
        service_panel_with(state, &settings).await
    } else {
        admin_panel(state).await
    };
    edit_panel(http, state, &callback, text, markup).await?;
    Ok(())
}

// ==================== 面板渲染 ====================

async fn start_panel(state: &AppState, role: Role) -> (String, serde_json::Value) {
    let name_hint = match role {
        Role::Admin => "管理员",
        Role::Authorized => "授权用户",
        Role::Regular => "用户",
    };
    let feature_line = match role {
        Role::Admin | Role::Authorized => {
            "发送文件即可生成链接；视频格式提供在线播放与下载按钮，其他格式仅提供下载按钮。"
        }
        Role::Regular => {
            if state.auth.whitelist_mode().await {
                "当前为白名单模式，你的账号尚未获得授权。发送 /info 查看状态。"
            } else {
                "发送文件即可生成链接；视频格式提供在线播放与下载按钮，其他格式仅提供下载按钮。"
            }
        }
    };
    let text = format!(
        "<b>文件下载机器人</b>\n\n身份：{}\n\n{}\n\n使用 /help 查看说明，/info 查看个人信息。",
        name_hint, feature_line
    );
    let mut rows: Vec<serde_json::Value> = Vec::new();
    if role == Role::Admin {
        rows.push(serde_json::json!([nav_button(
            "管理面板",
            "admin:menu:admin"
        )]));
    }
    rows.push(serde_json::json!([
        nav_button("帮助", "admin:nav:help"),
        nav_button("个人信息", "admin:nav:info"),
    ]));
    rows.push(serde_json::json!([nav_button("关闭", "admin:close")]));
    (text, serde_json::json!({"inline_keyboard": rows}))
}

const HELP_TEXT: &str = "<b>帮助说明</b>\n\n发送文件后，视频格式会返回在线播放和下载按钮，压缩包、文档及其他格式仅返回下载按钮。\n\n命令入口：\n/start 主菜单\n/help 本说明\n/info 个人信息\n/admin 管理面板（仅管理员）\n\n其余配置操作均通过按钮完成。";

async fn send_start_panel(
    http: &HttpClient,
    state: &AppState,
    chat_id: i64,
    role: Role,
) -> Result<()> {
    let (text, markup) = start_panel(state, role).await;
    send_html_with_keyboard(http, &state.config, chat_id, &text, markup).await?;
    Ok(())
}

async fn info_text(state: &AppState, from: Option<&TgUser>, user_id: i64) -> String {
    let role = role_of(state, user_id).await;
    let name = from.and_then(|u| u.first_name.as_deref()).unwrap_or("未知");
    let username = from
        .and_then(|u| u.username.as_deref())
        .map(|u| format!("@{u}"))
        .unwrap_or_else(|| "未设置".to_owned());
    let auth_status = match state.auth.grant_label(user_id).await {
        Some(label) => format!("已授权（{label}）"),
        None => {
            if state.auth.whitelist_mode().await {
                "未授权（白名单模式不可用）".to_owned()
            } else {
                "未授权（开放模式可用）".to_owned()
            }
        }
    };
    format!(
        "<b>个人信息</b>\n\n姓名：{}\n用户名：{}\n用户 ID：<code>{}</code>\n身份：{}\n授权状态：{}",
        escape_html(name),
        escape_html(&username),
        user_id,
        role.title(),
        auth_status
    )
}

async fn admin_panel(state: &AppState) -> (String, serde_json::Value) {
    let settings = state.admin.snapshot().await;
    let mode = if state.auth.whitelist_mode().await {
        "仅授权用户可用"
    } else {
        "所有用户可用"
    };
    let text = format!(
        "<b>管理面板</b>\n\n服务：{}\n文件接收：{}\n在线播放：{}\n文件下载：{}\n授权模式：{}\n\n请选择一个分类进入配置。",
        on_off(!settings.paused),
        on_off(settings.accepting_uploads),
        on_off(settings.stream_enabled),
        on_off(settings.download_enabled),
        mode,
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("服务开关", "admin:menu:service"), nav_button("性能配置", "admin:menu:performance")],
        [nav_button("接收类型", "admin:menu:types"), nav_button("用户授权", "admin:menu:auth")],
        [nav_button("运行策略", "admin:menu:runtime"), nav_button("链接与配额", "admin:menu:security")],
        [nav_button("链接审计", "admin:menu:links"), nav_button("分流 Bot", "admin:menu:bots")],
        [nav_button("返回主菜单", "admin:nav:home"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn send_admin_menu(http: &HttpClient, state: &AppState, chat_id: i64) -> Result<()> {
    let (text, markup) = admin_panel(state).await;
    send_html_with_keyboard(http, &state.config, chat_id, &text, markup).await?;
    Ok(())
}

async fn runtime_panel(state: &AppState) -> (String, serde_json::Value) {
    let s = state.admin.snapshot().await;
    let text = format!(
        "<b>运行策略</b>\n\n最大流并发：<code>{}</code>\n超时：<code>{}</code> 秒\n重试：<code>{}</code>\n分片：<code>{}</code> KiB\n链接令牌长度：<code>{}</code>（最低 5，无上限）\n\n点击项目并发送新值。",
        s.stream_concurrency,
        s.stream_timeout_sec,
        s.stream_max_retries,
        s.stream_chunk_size_bytes / 1024,
        s.hash_length
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("设置流并发", "admin:runtime:concurrency"), nav_button("设置超时", "admin:runtime:timeout")],
        [nav_button("设置重试", "admin:runtime:retries"), nav_button("设置分片 KiB", "admin:runtime:chunk_kib")],
        [nav_button("设置链接令牌长度", "admin:runtime:hash_length")],
        [nav_button("返回", "admin:menu:admin"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn security_panel(state: &AppState) -> (String, serde_json::Value) {
    let s = state.admin.snapshot().await;
    let signer = if state.config.signing_secret.is_some() {
        "由 LINK_SIGNING_SECRET 启用"
    } else {
        "未启用；密钥需通过部署环境配置"
    };
    let text = format!(
        "<b>链接与配额</b>\n\n签名：{}\nTTL：{} 秒\n用户绑定：{}\n旧链接：{}\n用户流并发：{}\n用户上传并发：{}\n每日上传次数：{}\n每日上传字节：{}\n文件保留秒数：{}\n\n0 表示不限额/永久保留。密钥不在聊天中显示或修改。",
        signer,
        s.signing_ttl_sec,
        on_off(s.signing_bind_user),
        on_off(s.allow_legacy_links),
        s.per_user_stream_limit,
        s.per_user_upload_limit,
        s.daily_upload_count_limit,
        s.daily_upload_bytes_limit,
        s.file_expiry_sec
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("签名 TTL", "admin:runtime:signing_ttl"), nav_button("用户绑定", "admin:toggle:bind_user")],
        [nav_button("旧链接兼容", "admin:toggle:legacy_links"), nav_button("用户流并发", "admin:runtime:user_stream_limit")],
        [nav_button("用户上传并发", "admin:runtime:user_upload_limit"), nav_button("每日上传次数", "admin:runtime:daily_upload_count")],
        [nav_button("每日上传字节", "admin:runtime:daily_upload_bytes"), nav_button("文件保留秒数", "admin:runtime:file_expiry")],
        [nav_button("返回", "admin:menu:admin"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn link_panel(_state: &AppState) -> (String, serde_json::Value) {
    let text = "<b>链接审计</b>\n\n按 token 查看最近访问时间、请求次数、状态码摘要和已计入的字节数。\n撤销后媒体接口返回 HTTP 410；恢复只解除撤销，已经过期的文件仍不可访问。访问摘要每 30 秒持久化一次。";
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("查看访问记录", "admin:input:link_access")],
        [nav_button("撤销链接", "admin:input:link_revoke"), nav_button("恢复链接", "admin:input:link_restore")],
        [nav_button("返回", "admin:menu:admin"), nav_button("关闭", "admin:close")]
    ]});
    (text.to_owned(), markup)
}

async fn download_bots_panel(state: &AppState) -> (String, serde_json::Value) {
    let settings = state.admin.snapshot().await;
    let health = state.download_bots.health_snapshot().await;
    let active_workers = state.download_bots.worker_ids().await;
    let mut lines = vec!["<b>分流 Bot 管理</b>".to_owned(), "分流 Bot 仅处理媒体读取；主 Bot 保持唯一更新与归档入口。令牌不会显示。目标群组/频道需管理员手动让 Bot 加入。".to_owned()];
    let mut rows = Vec::new();
    for bot in &settings.download_bots {
        let worker_health = health.iter().find(|worker| worker.bot_id == bot.bot_id);
        let active = active_workers.contains(&bot.bot_id);
        let target = bot
            .target_chat_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "未设置".into());
        lines.push(format!(
            "Bot <code>{}</code>：{}，工作池：{}，活动传输：{}，连续失败：{}，目标 chat_id：<code>{}</code>，最后检查：<code>{}</code>",
            bot.bot_id,
            worker_health.map(|worker| worker.status).unwrap_or("未连接"),
            if active { "启用" } else { "已停用" },
            worker_health.map(|worker| worker.active).unwrap_or_default(),
            worker_health.map(|worker| worker.consecutive_failures).unwrap_or_default(),
            target,
            worker_health.map(|worker| worker.last_checked_at).unwrap_or_default(),
        ));
        rows.push(serde_json::json!([
            nav_button(
                "生成/更新邀请",
                &format!("admin:bots:invite:{}", bot.bot_id)
            ),
            nav_button(
                "提升为管理员",
                &format!("admin:bots:promote:{}", bot.bot_id)
            ),
        ]));
        rows.push(serde_json::json!([nav_button(
            "删除/停用",
            &format!("admin:bots:remove:{}", bot.bot_id)
        )]));
    }
    rows.push(serde_json::json!([nav_button(
        "添加分流 Bot",
        "admin:input:worker_add"
    )]));
    rows.push(serde_json::json!([
        nav_button("返回", "admin:menu:admin"),
        nav_button("关闭", "admin:close")
    ]));
    (
        lines.join("\n\n"),
        serde_json::json!({"inline_keyboard": rows}),
    )
}

async fn service_panel(state: &AppState) -> (String, serde_json::Value) {
    let s = state.admin.snapshot().await;
    service_panel_with(state, &s).await
}

async fn service_panel_with(_state: &AppState, s: &AdminSettings) -> (String, serde_json::Value) {
    let text = format!(
        "<b>服务开关</b>\n\n总服务：{}\n文件接收：{}\n在线播放：{}\n文件下载：{}",
        on_off(!s.paused),
        on_off(s.accepting_uploads),
        on_off(s.stream_enabled),
        on_off(s.download_enabled),
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button(&format!("总服务 {}", state_mark(!s.paused)), "admin:pause"),
         nav_button(&format!("文件接收 {}", state_mark(s.accepting_uploads)), "admin:uploads")],
        [nav_button(&format!("在线播放 {}", state_mark(s.stream_enabled)), "admin:stream"),
         nav_button(&format!("文件下载 {}", state_mark(s.download_enabled)), "admin:download")],
        [nav_button("返回管理面板", "admin:menu:admin"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn performance_panel(state: &AppState) -> (String, serde_json::Value) {
    let s = state.admin.snapshot().await;
    performance_panel_with(state, &s).await
}

async fn performance_panel_with(
    _state: &AppState,
    s: &AdminSettings,
) -> (String, serde_json::Value) {
    let text = format!(
        "<b>性能配置</b>\n\n最大并发：<code>{}</code>\n读取超时：<code>{}</code> 秒\n重试次数：<code>{}</code>\n分片大小：<code>{}</code> KiB\n\n自动调优会根据设备 CPU 与内存重新设置以上四项。",
        s.stream_concurrency,
        s.stream_timeout_sec,
        s.stream_max_retries,
        s.stream_chunk_size_bytes / 1024
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("－", "admin:concurrency:-"), nav_button(&format!("并发 {}", s.stream_concurrency), "admin:noop"), nav_button("＋", "admin:concurrency:+")],
        [nav_button("－", "admin:timeout:-"), nav_button(&format!("超时 {}s", s.stream_timeout_sec), "admin:noop"), nav_button("＋", "admin:timeout:+")],
        [nav_button("－", "admin:retry:-"), nav_button(&format!("重试 {}", s.stream_max_retries), "admin:noop"), nav_button("＋", "admin:retry:+")],
        [nav_button("－", "admin:chunk:-"), nav_button(&format!("分片 {}KiB", s.stream_chunk_size_bytes / 1024), "admin:noop"), nav_button("＋", "admin:chunk:+")],
        [nav_button("自动调优", "admin:tune"), nav_button("恢复默认", "admin:reset")],
        [nav_button("返回管理面板", "admin:menu:admin"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn types_panel(state: &AppState) -> (String, serde_json::Value) {
    let s = state.admin.snapshot().await;
    let lines: Vec<String> = FILE_TYPE_KEYS
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .map(|key| {
                    let mark = if s.type_enabled(key) {
                        "[开]"
                    } else {
                        "[关]"
                    };
                    format!("{}{}", mark, file_type_label(key))
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect();
    let text = format!(
        "<b>接收类型</b>\n\n{}\n\n关闭后该类型文件不再生成任务。",
        lines.join("\n")
    );
    let mut rows: Vec<serde_json::Value> = FILE_TYPE_KEYS
        .chunks(2)
        .map(|chunk| {
            serde_json::json!(
                chunk
                    .iter()
                    .map(|key| {
                        let mark = if s.type_enabled(key) {
                            "[开]"
                        } else {
                            "[关]"
                        };
                        nav_button(
                            &format!("{}{}", mark, file_type_label(key)),
                            &format!("admin:type:{key}"),
                        )
                    })
                    .collect::<Vec<_>>()
            )
        })
        .collect();
    rows.push(serde_json::json!([
        nav_button("返回管理面板", "admin:menu:admin"),
        nav_button("关闭", "admin:close"),
    ]));
    (text, serde_json::json!({"inline_keyboard": rows}))
}

async fn auth_panel(state: &AppState) -> (String, serde_json::Value) {
    let mode = if state.auth.whitelist_mode().await {
        "仅授权用户可用"
    } else {
        "所有用户可用"
    };
    let count = state.auth.count().await;
    let text = format!(
        "<b>用户授权</b>\n\n授权模式：{}\n有效授权：{} 人\n\n新增授权需发送一次用户 ID；加时长与删除授权可直接在列表中点击完成。",
        mode, count
    );
    let markup = serde_json::json!({"inline_keyboard": [
        [nav_button("新增授权", "admin:input:authorize"), nav_button("授权列表", "admin:auth:list")],
        [nav_button("白名单开关", "admin:whitelist:toggle")],
        [nav_button("返回管理面板", "admin:menu:admin"), nav_button("关闭", "admin:close")],
    ]});
    (text, markup)
}

async fn auth_list_panel(state: &AppState) -> (String, serde_json::Value) {
    let grants = state.auth.list().await;
    let mode = if state.auth.whitelist_mode().await {
        "白名单模式"
    } else {
        "开放模式"
    };
    let text = format!(
        "<b>授权列表</b>\n\n模式：{}　共 {} 人\n\n点击用户进入详情，可快速加时长或删除授权。",
        mode,
        grants.len()
    );
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for (id, grant) in &grants {
        let label = state.auth.display_label(*id).await;
        rows.push(serde_json::json!([nav_button(
            &format!("{label} · {}", grant.label()),
            &format!("admin:user:{id}")
        )]));
    }
    rows.push(serde_json::json!([
        nav_button("返回用户授权", "admin:menu:auth"),
        nav_button("关闭", "admin:close"),
    ]));
    (text, serde_json::json!({"inline_keyboard": rows}))
}

/// 单个用户的授权详情：展示身份信息与剩余时长，并提供加时与删除按钮。
async fn user_detail_panel(state: &AppState, user_id: i64) -> (String, serde_json::Value) {
    let label = state.auth.display_label(user_id).await;
    let grant = state
        .auth
        .grant_label(user_id)
        .await
        .unwrap_or_else(|| "未授权".to_owned());
    let role = if state.config.admin_ids.contains(&user_id) {
        "管理员"
    } else if state.auth.is_authorized(user_id).await {
        "授权用户"
    } else {
        "普通用户"
    };
    let text = format!(
        "<b>用户详情</b>\n\n用户：{}\n用户 ID：<code>{}</code>\n身份：{}\n授权状态：{}",
        escape_html(&label),
        user_id,
        role,
        grant
    );
    let base = format!("admin:extend:{user_id}:");
    let markup = serde_json::json!({"inline_keyboard": [
        [
            nav_button("+1 小时", &format!("{base}3600")),
            nav_button("+1 天", &format!("{base}86400")),
        ],
        [
            nav_button("+7 天", &format!("{base}604800")),
            nav_button("+30 天", &format!("{base}2592000")),
        ],
        [nav_button("永久授权", &format!("admin:forever:{user_id}"))],
        [nav_button("删除授权", &format!("admin:remove:{user_id}"))],
        [
            nav_button("返回授权列表", "admin:auth:list"),
            nav_button("关闭", "admin:close"),
        ],
    ]});
    (text, markup)
}

// ==================== 通用发送/编辑辅助 ====================

fn nav_button(text: &str, action: &str) -> serde_json::Value {
    serde_json::json!({"text": text, "callback_data": action})
}

/// 剥离内联按钮 callback_data 的统一前缀。
fn strip_action_prefix(raw: &str) -> &str {
    raw.strip_prefix("admin:").unwrap_or(raw)
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "开启" } else { "关闭" }
}

fn state_mark(enabled: bool) -> &'static str {
    if enabled { "[开]" } else { "[关]" }
}

async fn edit_panel(
    http: &HttpClient,
    state: &AppState,
    callback: &CallbackQuery,
    text: String,
    markup: serde_json::Value,
) -> Result<()> {
    // 用户侧操作失败（回调过期、消息内容未变化、消息已删除）不应中断整体处理
    answer_callback(http, state, &callback.id, "已更新", false).await?;
    if let Some(message) = &callback.message {
        let payload = serde_json::json!({
            "chat_id": message.chat.id,
            "message_id": message.message_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": markup,
        });
        if let Err(error) =
            bot_api_call::<SentMessage>(http, &state.config, "editMessageText", &payload).await
        {
            warn!(%error, "编辑面板消息失败（可能已删除或未变化）");
        }
    }
    Ok(())
}

async fn delete_message(
    http: &HttpClient,
    state: &AppState,
    chat_id: i64,
    message_id: i32,
) -> Result<()> {
    let payload = serde_json::json!({"chat_id": chat_id, "message_id": message_id});
    if let Err(error) = bot_api_call::<bool>(http, &state.config, "deleteMessage", &payload).await {
        warn!(%error, "删除面板消息失败（可能已删除）");
    }
    Ok(())
}

async fn answer_callback(
    http: &HttpClient,
    state: &AppState,
    callback_id: &str,
    text: &str,
    show_alert: bool,
) -> Result<()> {
    let payload = serde_json::json!({
        "callback_query_id": callback_id, "text": text, "show_alert": show_alert,
    });
    // 回调有效期约 10 秒，过期应答会失败；此类用户侧失败不影响主流程
    if let Err(error) =
        bot_api_call::<bool>(http, &state.config, "answerCallbackQuery", &payload).await
    {
        warn!(%error, "应答回调查询失败（可能已过期）");
    }
    Ok(())
}

fn help_keyboard() -> serde_json::Value {
    serde_json::json!({"inline_keyboard": [
        [nav_button("返回主菜单", "admin:nav:home"), nav_button("个人信息", "admin:nav:info")],
        [nav_button("关闭", "admin:close")],
    ]})
}

fn info_keyboard() -> serde_json::Value {
    serde_json::json!({"inline_keyboard": [
        [nav_button("返回主菜单", "admin:nav:home"), nav_button("帮助", "admin:nav:help")],
        [nav_button("关闭", "admin:close")],
    ]})
}

/// 解析时长：30m / 2h / 7d / 12（纯数字按分钟）
fn parse_duration(value: &str) -> Option<i64> {
    let value = value.trim().to_ascii_lowercase();
    let (num, unit) = match value.chars().last()? {
        'm' => (&value[..value.len() - 1], 60i64),
        'h' => (&value[..value.len() - 1], 3600i64),
        'd' => (&value[..value.len() - 1], 86400i64),
        _ => (value.as_str(), 60i64),
    };
    num.parse::<i64>().ok().map(|n| n * unit).filter(|s| *s > 0)
}

// ==================== 消息处理 ====================

async fn process_message(
    http: &HttpClient,
    state: &AppState,
    message: &IncomingMessage,
) -> Result<()> {
    if message.chat.kind != "private" {
        return Ok(());
    }
    let owner_id = message
        .from
        .as_ref()
        .map(|u| u.id)
        .unwrap_or(message.chat.id);

    if let Some(text) = message.text.as_deref() {
        let command = text
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .split('@')
            .next()
            .unwrap_or_default();
        if matches!(command, "/start" | "/help" | "/admin" | "/info") {
            if handle_command(http, state, message, command, owner_id).await? {
                return Ok(());
            }
        }
        // 管理员对话式输入优先于其他处理
        if role_of(state, owner_id).await == Role::Admin {
            if handle_pending_input(http, state, message, owner_id).await? {
                return Ok(());
            }
        } else {
            state.pending.write().await.remove(&owner_id);
        }
    }

    // 记录用户展示信息，便于在授权列表中按用户名与姓名辨识
    if let Some(from) = message.from.as_ref() {
        let _ = state
            .auth
            .remember_profile(
                owner_id,
                from.username.as_deref(),
                from.first_name.as_deref(),
            )
            .await;
    }

    // 授权检查：管理员始终放行，其余用户在白名单模式下需已授权
    let is_admin = state.config.admin_ids.contains(&owner_id);
    if !state.auth.is_allowed_with_admin(owner_id, is_admin).await {
        return Ok(());
    }
    let settings = state.admin.snapshot().await;
    if settings.paused || !settings.accepting_uploads {
        if extract_file(message).is_some() {
            send_text(
                http,
                &state.config,
                message.chat.id,
                "文件接收目前已暂停，请稍后再试。",
            )
            .await?;
        }
        return Ok(());
    }
    if let Some(type_key) = file_type_of(message)
        && !settings.type_enabled(type_key)
    {
        send_text(
            http,
            &state.config,
            message.chat.id,
            &format!(
                "「{}」类型的接收已关闭，请联系管理员开启。",
                file_type_label(type_key)
            ),
        )
        .await?;
        return Ok(());
    }
    let Some(file) = extract_file(message) else {
        return Ok(());
    };

    let file_name = file
        .file_name
        .clone()
        .unwrap_or_else(|| format!("文件_{}", file.file_unique_id));
    let file_size = match file.file_size {
        Some(size) => size,
        None => bot_api_call::<FilePath>(
            http,
            &state.config,
            "getFile",
            &serde_json::json!({"file_id": file.file_id}),
        )
        .await?
        .file_size
        .unwrap_or(0),
    };
    let mime_type = file.mime_type.clone().unwrap_or_else(|| {
        mime_guess::from_path(&file_name)
            .first_or_octet_stream()
            .to_string()
    });
    let inline_playback = supports_inline_playback(&file_name, &mime_type);

    // 查重：同一文件（按 Telegram 文件唯一 ID）已存在时直接返回首次生成的链接，
    // 不再转发到归档频道，避免重复占用频道空间。
    if let Some(existing) = state.index.find_duplicate(&file.file_unique_id).await {
        // 清理历史上重复转发到归档频道的消息（保留首次那条），并移除多余的索引条目
        cleanup_duplicates(http, state, &file.file_unique_id, &existing.token).await;

        let download = public_link(
            &state.config,
            &settings,
            "download",
            &existing.token,
            owner_id,
        );
        let stream =
            supports_inline_playback(&existing.file_name, &existing.mime_type).then(|| {
                public_link(
                    &state.config,
                    &settings,
                    "player",
                    &existing.token,
                    owner_id,
                )
            });
        let reply = format!(
            "文件名：<code>{}</code>\n文件大小：<code>{}</code>\n\n下载地址：<code>{}</code>",
            escape_html(&existing.file_name),
            human_size(existing.file_size),
            escape_html(&download)
        );
        let keyboard = file_keyboard(&download, stream.as_deref());
        send_html_with_keyboard(http, &state.config, message.chat.id, &reply, keyboard).await?;
        info!(
            message_id = message.message_id,
            %existing.token,
            file_unique_id = %file.file_unique_id,
            "重复文件已存在，返回首次链接且不转发"
        );
        return Ok(());
    }

    let upload_permit = match state.auth.try_reserve_upload_with_limits(
        owner_id,
        file_size,
        settings.per_user_upload_limit,
        settings.daily_upload_count_limit,
        settings.daily_upload_bytes_limit,
    ) {
        Ok(permit) => permit,
        Err(error) => {
            let text = format!("<b>上传受限</b>：{}", escape_html(&error.to_string()));
            let payload = serde_json::json!({
                "chat_id": message.chat.id,
                "text": text,
                "parse_mode": "HTML",
            });
            bot_api_call::<SentMessage>(http, &state.config, "sendMessage", &payload).await?;
            return Ok(());
        }
    };
    let token_full = make_hash(&file_name, file_size, &mime_type, &file.file_unique_id);
    let reservation = state
        .index
        .reserve_token(&token_full, settings.hash_length, Duration::from_secs(120))
        .await?;
    let token = reservation.token().to_owned();
    let archived = match bot_api_call::<SentMessage>(
        http,
        &state.config,
        "copyMessage",
        &serde_json::json!({
            "chat_id": state.config.log_channel,
            "from_chat_id": message.chat.id,
            "message_id": message.message_id,
        }),
    )
    .await
    {
        Ok(archived) => archived,
        Err(error) => {
            reservation.release().await;
            return Err(error);
        }
    };
    let entry = FileEntry {
        token: token.clone(),
        channel_message_id: archived.message_id,
        file_name: file_name.clone(),
        file_size,
        mime_type,
        file_unique_id: file.file_unique_id,
        owner_id,
        source_chat_id: message.chat.id,
        source_message_id: message.message_id,
        file_id: file.file_id.clone(),
        expires_at: (settings.file_expiry_sec > 0).then(|| {
            unix_now().saturating_add(settings.file_expiry_sec.min(i64::MAX as u64) as i64)
        }),
        revoked_at: None,
        access: AccessSummary::default(),
    };
    reservation.commit(entry).await?;
    upload_permit.commit();
    // 下载链接只使用随机 hash，文件名由服务端 Content-Disposition 自动识别
    let download = public_link(&state.config, &settings, "download", &token, owner_id);
    let stream =
        inline_playback.then(|| public_link(&state.config, &settings, "player", &token, owner_id));
    let mut reply = format!(
        "文件名：<code>{}</code>\n文件大小：<code>{}</code>\n\n下载地址：<code>{}</code>",
        escape_html(&file_name),
        human_size(file_size),
        escape_html(&download)
    );
    if state.config.public_url_is_loopback() {
        reply.push_str("\n\nPUBLIC_URL 仍是本机地址，手机等外部设备无法访问；请在 fsb.env 中改为公网地址并重启。");
    }
    let keyboard = file_keyboard(&download, stream.as_deref());
    send_html_with_keyboard(http, &state.config, message.chat.id, &reply, keyboard).await?;
    info!(message_id = message.message_id, archived_id = archived.message_id, %token, %file_name, file_size, "Telegram 文件已归档");
    Ok(())
}

fn supports_inline_playback(file_name: &str, mime_type: &str) -> bool {
    const ARCHIVE_EXTENSIONS: &[&str] = &[
        "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "cab", "tgz", "zst", "lz", "lz4",
        "apk", "deb", "rpm", "jar", "war", "dmg",
    ];
    const VIDEO_EXTENSIONS: &[&str] = &[
        "mp4", "m4v", "mov", "webm", "mkv", "avi", "wmv", "flv", "ts", "mpeg", "mpg", "3gp", "ogv",
    ];

    let extension = file_name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mime = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let archive_mime = mime.contains("zip")
        || mime.contains("rar")
        || mime.contains("7z")
        || mime.contains("tar")
        || mime.contains("gzip")
        || mime.contains("bzip")
        || mime.contains("compressed")
        || mime.contains("x-xz")
        || mime.contains("java-archive");

    !archive_mime
        && !ARCHIVE_EXTENSIONS.iter().any(|item| *item == extension)
        && (mime.starts_with("video/") || VIDEO_EXTENSIONS.iter().any(|item| *item == extension))
}

fn file_keyboard(download_url: &str, player_url: Option<&str>) -> serde_json::Value {
    let mut buttons = Vec::with_capacity(if player_url.is_some() { 2 } else { 1 });
    if let Some(player_url) = player_url {
        buttons.push(serde_json::json!({"text": "在线播放", "url": player_url}));
    }
    buttons.push(serde_json::json!({"text": "下载", "url": download_url}));
    serde_json::json!({"inline_keyboard": [buttons]})
}

/// 判定消息所属的文件类型键，用于按类型开关接收。
fn file_type_of(message: &IncomingMessage) -> Option<&'static str> {
    if message.document.is_some() {
        let candidate = message
            .document
            .as_ref()
            .and_then(|f| f.file_name.as_deref())
            .unwrap_or_default();
        let mime = message
            .document
            .as_ref()
            .and_then(|f| f.mime_type.as_deref())
            .unwrap_or_default();
        let archive_ext = [
            ".zip", ".rar", ".7z", ".tar", ".gz", ".bz2", ".xz", ".iso", ".cab", ".tgz",
        ];
        let is_archive = archive_ext
            .iter()
            .any(|ext| candidate.to_ascii_lowercase().ends_with(ext))
            || mime.contains("zip")
            || mime.contains("rar")
            || mime.contains("7z")
            || mime.contains("tar")
            || mime.contains("gzip")
            || mime.contains("compressed");
        return Some(if is_archive { "archive" } else { "document" });
    }
    if message.video.is_some() {
        return Some("video");
    }
    if message.audio.is_some() {
        return Some("audio");
    }
    if message.animation.is_some() {
        return Some("animation");
    }
    if message.sticker.is_some() {
        return Some("sticker");
    }
    if message.video_note.is_some() || message.voice.is_some() {
        return Some("voice");
    }
    if message.photo.is_some() {
        return Some("image");
    }
    None
}

fn extract_file(message: &IncomingMessage) -> Option<TgFile> {
    if let Some(file) = &message.document {
        return Some(file.clone());
    }
    if let Some(file) = &message.video {
        return Some(file.clone());
    }
    if let Some(file) = &message.audio {
        return Some(file.clone());
    }
    if let Some(file) = &message.animation {
        return Some(file.clone());
    }
    if let Some(file) = &message.sticker {
        return Some(file.clone());
    }
    if let Some(file) = &message.video_note {
        return Some(file.clone());
    }
    if let Some(file) = &message.voice {
        return Some(file.clone());
    }
    message
        .photo
        .as_ref()?
        .iter()
        .max_by_key(|p| p.width.saturating_mul(p.height))
        .map(|p| TgFile {
            file_id: p.file_id.clone(),
            file_unique_id: p.file_unique_id.clone(),
            file_name: Some("照片.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            file_size: p.file_size,
        })
}

/// 清理同一文件的重复索引与已转发的归档消息，仅保留 keep_token 对应的首次条目。
async fn cleanup_duplicates(
    http: &HttpClient,
    state: &AppState,
    file_unique_id: &str,
    keep_token: &str,
) {
    let entries = state.index.list_by_file_unique_id(file_unique_id).await;
    for entry in entries {
        if entry.token == keep_token {
            continue;
        }
        // 删除归档频道中多余的消息
        if entry.channel_message_id > 0 {
            let payload = serde_json::json!({
                "chat_id": state.config.log_channel,
                "message_id": entry.channel_message_id,
            });
            if let Err(error) =
                bot_api_call::<bool>(http, &state.config, "deleteMessage", &payload).await
            {
                warn!(%error, token = %entry.token, "删除重复归档消息失败");
            }
        }
        if let Err(error) = state.index.remove(&entry.token).await {
            warn!(%error, token = %entry.token, "移除重复索引失败");
        } else {
            info!(token = %entry.token, keep = %keep_token, "已清理重复索引条目");
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn public_link(
    config: &Config,
    settings: &AdminSettings,
    kind: &str,
    token: &str,
    user_id: i64,
) -> String {
    let base = format!("{}/{}/{}", config.public_url, kind, token);
    let Some(signer) = LinkSigner::from_settings(config.signing_secret.as_deref(), settings) else {
        return base;
    };
    match signer.issue(token, Some(user_id)) {
        Ok(link) => {
            let mut url = format!("{base}?expires={}&sig={}", link.expires_at, link.signature);
            if signer.binds_user() {
                url.push_str(&format!("&uid={user_id}"));
            }
            url
        }
        Err(error) => {
            warn!(%error, %token, "生成签名链接失败，回退到旧链接");
            base
        }
    }
}

async fn send_text(http: &HttpClient, config: &Config, chat_id: i64, text: &str) -> Result<()> {
    let payload = serde_json::json!({"chat_id": chat_id, "text": text});
    bot_api_call::<SentMessage>(http, config, "sendMessage", &payload).await?;
    Ok(())
}

async fn send_html(http: &HttpClient, config: &Config, chat_id: i64, text: &str) -> Result<()> {
    let payload = serde_json::json!({"chat_id": chat_id, "text": text, "parse_mode": "HTML", "disable_web_page_preview": true});
    bot_api_call::<SentMessage>(http, config, "sendMessage", &payload).await?;
    Ok(())
}

async fn send_html_with_keyboard(
    http: &HttpClient,
    config: &Config,
    chat_id: i64,
    text: &str,
    reply_markup: serde_json::Value,
) -> Result<()> {
    let payload = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
        "reply_markup": reply_markup,
    });
    bot_api_call::<SentMessage>(http, config, "sendMessage", &payload).await?;
    Ok(())
}

async fn bot_api_call<T: for<'de> Deserialize<'de>>(
    http: &HttpClient,
    config: &Config,
    method: &str,
    payload: &serde_json::Value,
) -> Result<T> {
    let response: ApiResponse<T> = http
        .post(api_url(&config.bot_token, method))
        .json(payload)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !response.ok {
        anyhow::bail!(
            "Telegram API 方法 {method} 调用失败：{}",
            response.description.as_deref().unwrap_or("未知错误")
        );
    }
    response.result.context("Telegram API 响应缺少 result 字段")
}
fn api_url(token: &str, method: &str) -> String {
    format!("https://api.telegram.org/bot{token}/{method}")
}
fn file_access_text(entry: &FileEntry) -> String {
    let now = unix_now();
    let status = if entry.revoked_at.is_some() {
        "已撤销"
    } else if entry.expires_at.is_some_and(|expires_at| expires_at <= now) {
        "已过期"
    } else {
        "有效"
    };
    let last_access = entry
        .access
        .last_access_at
        .map(|value| value.to_string())
        .unwrap_or_else(|| "暂无".to_owned());
    let last_status = entry
        .access
        .last_status
        .map(|value| value.to_string())
        .unwrap_or_else(|| "暂无".to_owned());
    let status_counts = if entry.access.status_counts.is_empty() {
        "暂无".to_owned()
    } else {
        entry
            .access
            .status_counts
            .iter()
            .map(|(code, count)| format!("{code}: {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "<b>文件链接访问摘要</b>\n\nToken：<code>{}</code>\n文件：<code>{}</code>\n状态：{}\n最近访问：<code>{}</code>\n请求次数：<code>{}</code>\n计入字节：<code>{}</code>\n最近状态码：<code>{}</code>\n状态统计：<code>{}</code>",
        escape_html(&entry.token),
        escape_html(&entry.file_name),
        status,
        last_access,
        entry.access.requests,
        human_size(entry.access.bytes_served),
        last_status,
        escape_html(&status_counts),
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let precision = if value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    format!("{value:.precision$} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::{
        file_access_text, file_keyboard, human_size, parse_duration, strip_action_prefix,
        supports_inline_playback,
    };
    use crate::store::{AccessSummary, FileEntry};

    #[test]
    fn formats_file_access_summary_without_leaking_markup() {
        let entry = FileEntry {
            token: "audit-token".to_owned(),
            channel_message_id: 1,
            file_name: "report <final>.mp4".to_owned(),
            file_size: 10,
            mime_type: "video/mp4".to_owned(),
            file_unique_id: "unique".to_owned(),
            owner_id: 1,
            source_chat_id: 1,
            source_message_id: 1,
            file_id: "file-id".to_owned(),
            expires_at: None,
            revoked_at: Some(1),
            access: AccessSummary {
                last_access_at: Some(1_700_000_000),
                last_status: Some(410),
                requests: 2,
                bytes_served: 1024,
                status_counts: [(410, 1), (206, 1)].into_iter().collect(),
            },
        };
        let rendered = file_access_text(&entry);
        assert!(rendered.contains("状态：已撤销"));
        assert!(rendered.contains("report &lt;final&gt;.mp4"));
        assert!(rendered.contains("410: 1"));
        assert!(rendered.contains("请求次数：<code>2</code>"));
    }

    #[test]
    fn formats_human_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.00 KB");
        assert_eq!(human_size(1712778239), "1.60 GB");
    }

    #[test]
    fn selects_inline_playback_by_media_format() {
        assert!(supports_inline_playback(
            "movie.mp4",
            "application/octet-stream"
        ));
        assert!(supports_inline_playback("MOVIE.MKV", "video/x-matroska"));
        assert!(supports_inline_playback(
            "clip.bin",
            "video/mp4; charset=binary"
        ));
        assert!(!supports_inline_playback("song.mp3", "audio/mpeg"));
        assert!(!supports_inline_playback("photo.jpg", "image/jpeg"));
        assert!(!supports_inline_playback(
            "backup.tar.gz",
            "application/gzip"
        ));
        assert!(!supports_inline_playback("archive.zip", "application/zip"));
        assert!(!supports_inline_playback("report.pdf", "application/pdf"));
        assert!(!supports_inline_playback(
            "unknown.bin",
            "application/octet-stream"
        ));
    }

    #[test]
    fn builds_smart_file_keyboard() {
        let media = file_keyboard(
            "https://example.test/download",
            Some("https://example.test/stream"),
        );
        assert_eq!(media["inline_keyboard"][0].as_array().unwrap().len(), 2);
        assert_eq!(media["inline_keyboard"][0][0]["text"], "在线播放");

        let archive = file_keyboard("https://example.test/download", None);
        assert_eq!(archive["inline_keyboard"][0].as_array().unwrap().len(), 1);
        assert_eq!(archive["inline_keyboard"][0][0]["text"], "下载");
    }

    #[test]
    fn strips_action_prefix() {
        assert_eq!(strip_action_prefix("admin:pause"), "pause");
        assert_eq!(
            strip_action_prefix("admin:menu:performance"),
            "menu:performance"
        );
        assert_eq!(strip_action_prefix("admin:type:video"), "type:video");
        // 无前缀的旧数据保持原样，便于兼容
        assert_eq!(strip_action_prefix("pause"), "pause");
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("30m"), Some(1800));
        assert_eq!(parse_duration("2h"), Some(7200));
        assert_eq!(parse_duration("7d"), Some(604800));
        assert_eq!(parse_duration("12"), Some(720));
        assert_eq!(parse_duration("0m"), None);
        assert_eq!(parse_duration("abc"), None);
    }
}
