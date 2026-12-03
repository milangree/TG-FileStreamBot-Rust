use crate::{
    AppState,
    admin::AdminSettings,
    admin::{FILE_TYPE_KEYS, file_type_label},
    config::Config,
    store::{FileEntry, make_hash},
};
use anyhow::{Context, Result};
use reqwest::Client as HttpClient;
use serde::Deserialize;
use std::time::Duration;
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
}
#[derive(Debug, Deserialize)]
struct TgChat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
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
                warn!(%error, "处理管理员按钮回调失败");
            }
            if let Some(message) = update.message
                && let Err(error) = process_message(&http, &state, &message).await
            {
                warn!(%error, message_id = message.message_id, "处理收到的消息失败");
            }
        }
    }
}

async fn process_callback(
    http: &HttpClient,
    state: &AppState,
    callback: CallbackQuery,
) -> Result<()> {
    if !state.config.admin_ids.contains(&callback.from.id) {
        answer_callback(
            http,
            state,
            &callback.id,
            "此菜单仅限机器人管理员使用",
            true,
        )
        .await?;
        return Ok(());
    }
    let action = callback.data.as_deref().unwrap_or_default();
    let Some(action) = action.strip_prefix("admin:") else {
        answer_callback(http, state, &callback.id, "无效的管理操作", true).await?;
        return Ok(());
    };
    if action == "noop" {
        answer_callback(http, state, &callback.id, "这是当前参数值", false).await?;
        return Ok(());
    }
    if action == "close" {
        answer_callback(http, state, &callback.id, "已关闭管理面板", false).await?;
        if let Some(message) = callback.message {
            let payload = serde_json::json!({
                "chat_id": message.chat.id,
                "message_id": message.message_id,
            });
            bot_api_call::<bool>(http, &state.config, "deleteMessage", &payload).await?;
        }
        return Ok(());
    }
    // 授权与文件类型子菜单：不写入 AdminSettings，直接刷新面板
    if matches!(action, "authhelp" | "authlist" | "authback" | "types") {
        let settings = state.admin.snapshot().await;
        let (text, markup) = match action {
            "types" => (
                "🗂 <b>接收文件类型开关</b>\n\n点击按钮开启/关闭对应类型，关闭后该类型文件不再生成任务。".to_owned(),
                file_type_keyboard(&settings),
            ),
            "authhelp" => (
                "🔐 <b>用户授权管理</b>\n\n直接发送以下命令：\n• <code>/auth &lt;用户ID&gt; [时长]</code> 授权，时长如 30m／2h／7d，不填为永久\n• <code>/unauth &lt;用户ID&gt;</code> 取消授权\n• <code>/authlist</code> 查看授权列表\n• <code>/whitelist</code> 切换白名单模式\n\n白名单模式下仅授权用户可使用机器人。".to_owned(),
                admin_keyboard(&settings),
            ),
            "authlist" => {
                let grants = state.auth.list().await;
                let mode = if state.auth.whitelist_mode().await {
                    "白名单模式"
                } else {
                    "开放模式"
                };
                let mut lines = vec![format!("📋 <b>授权列表</b>｜{mode}｜共 {} 人", grants.len())];
                for (id, grant) in grants {
                    lines.push(format!("• {id} - {}", grant.label()));
                }
                (lines.join("\n"), admin_keyboard(&settings))
            }
            _ => (admin_menu_text(&settings, state.auth.whitelist_mode().await), admin_keyboard(&settings)),
        };
        answer_callback(http, state, &callback.id, "已刷新", false).await?;
        if let Some(message) = callback.message {
            let payload = serde_json::json!({
                "chat_id": message.chat.id,
                "message_id": message.message_id,
                "text": text,
                "parse_mode": "HTML",
                "reply_markup": markup,
            });
            bot_api_call::<SentMessage>(http, &state.config, "editMessageText", &payload).await?;
        }
        return Ok(());
    }
    let result = {
        let _stream_gate = state.stream_gate.lock().await;
        state.admin.update(action).await
    };
    let settings = match result {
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
    if let Some(message) = callback.message {
        // 文件类型切换后停留在类型子菜单，方便连续开关
        let (text, markup) = if action.starts_with("type:") {
            (
                "🗂 <b>接收文件类型开关</b>\n\n点击按钮开启/关闭对应类型，关闭后该类型文件不再生成任务。".to_owned(),
                file_type_keyboard(&settings),
            )
        } else {
            (
                admin_menu_text(&settings, state.auth.whitelist_mode().await),
                admin_keyboard(&settings),
            )
        };
        let payload = serde_json::json!({
            "chat_id": message.chat.id,
            "message_id": message.message_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": markup,
        });
        bot_api_call::<SentMessage>(http, &state.config, "editMessageText", &payload).await?;
    }
    Ok(())
}

fn admin_menu_text(settings: &AdminSettings, whitelist_mode: bool) -> String {
    let status = |enabled| if enabled { "开启" } else { "关闭" };
    let auth_mode = if whitelist_mode {
        "仅授权用户可用"
    } else {
        "所有用户可用"
    };
    let type_lines: Vec<String> = FILE_TYPE_KEYS
        .chunks(4)
        .map(|chunk| {
            chunk
                .iter()
                .map(|key| {
                    let mark = if settings.type_enabled(key) {
                        "✅"
                    } else {
                        "❌"
                    };
                    format!("{}{}", mark, file_type_label(key))
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect();
    format!(
        "⚙️ <b>机器人管理面板</b>\n\n服务：{}\n文件接收：{}\n在线播放：{}\n文件下载：{}\n最大并发：{}\n读取超时：{} 秒\n重试次数：{}\n授权模式：{}\n\n接收类型：\n{}\n\n点击下方按钮调整设置。用户授权命令：<code>/auth</code> 授权 · <code>/unauth</code> 取消 · <code>/authlist</code> 列表 · <code>/whitelist</code> 白名单。",
        status(!settings.paused),
        status(settings.accepting_uploads),
        status(settings.stream_enabled),
        status(settings.download_enabled),
        settings.stream_concurrency,
        settings.stream_timeout_sec,
        settings.stream_max_retries,
        auth_mode,
        type_lines.join("\n"),
    )
}

fn admin_keyboard(settings: &AdminSettings) -> serde_json::Value {
    let button = |text: String, action: &str| {
        serde_json::json!({
            "text": text, "callback_data": format!("admin:{action}"),
        })
    };
    let flag = |enabled: bool| if enabled { "●" } else { "○" };
    serde_json::json!({"inline_keyboard": [
        [button(format!("{} 服务 {}", flag(!settings.paused), if settings.paused { "启动" } else { "暂停" }), "pause")],
        [button(format!("{} 文件接收 {}", flag(settings.accepting_uploads), if settings.accepting_uploads { "暂停" } else { "开启" }), "uploads")],
        [button(format!("{} 播放 {}", flag(settings.stream_enabled), if settings.stream_enabled { "关闭" } else { "开启" }), "stream"),
         button(format!("{} 下载 {}", flag(settings.download_enabled), if settings.download_enabled { "关闭" } else { "开启" }), "download")],
        [button("－".into(), "concurrency:-"), button(format!("并发 {}", settings.stream_concurrency), "noop"), button("＋".into(), "concurrency:+")],
        [button("－".into(), "timeout:-"), button(format!("超时 {}s", settings.stream_timeout_sec), "noop"), button("＋".into(), "timeout:+")],
        [button("－".into(), "retry:-"), button(format!("重试 {}", settings.stream_max_retries), "noop"), button("＋".into(), "retry:+")],
        [button("自动调优".into(), "tune"), button("恢复默认".into(), "reset")],
        [button("用户授权".into(), "authhelp"), button("授权列表".into(), "authlist")],
        [button("接收类型开关".into(), "types"), button("❌ 关闭".into(), "close")],
    ]})
}

/// 生成文件类型开关按钮，每种类型一个切换按钮。
fn file_type_keyboard(settings: &AdminSettings) -> serde_json::Value {
    let button = |text: String, action: &str| {
        serde_json::json!({
            "text": text, "callback_data": format!("admin:{action}"),
        })
    };
    let mut rows: Vec<serde_json::Value> = FILE_TYPE_KEYS
        .chunks(2)
        .map(|chunk| {
            serde_json::json!(
                chunk
                    .iter()
                    .map(|key| {
                        let mark = if settings.type_enabled(key) {
                            "✅"
                        } else {
                            "❌"
                        };
                        button(
                            format!("{mark}{}", file_type_label(key)),
                            &format!("type:{key}"),
                        )
                    })
                    .collect::<Vec<_>>()
            )
        })
        .collect();
    rows.push(serde_json::json!([
        button("返回主菜单".into(), "authback"),
        button("❌ 关闭".into(), "close"),
    ]));
    serde_json::json!({"inline_keyboard": rows})
}

async fn send_admin_menu(http: &HttpClient, state: &AppState, chat_id: i64) -> Result<()> {
    let settings = state.admin.snapshot().await;
    let whitelist_mode = state.auth.whitelist_mode().await;
    let payload = serde_json::json!({
        "chat_id": chat_id, "text": admin_menu_text(&settings, whitelist_mode), "parse_mode": "HTML",
        "reply_markup": admin_keyboard(&settings), "disable_web_page_preview": true,
    });
    bot_api_call::<SentMessage>(http, &state.config, "sendMessage", &payload).await?;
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
    bot_api_call::<bool>(http, &state.config, "answerCallbackQuery", &payload).await?;
    Ok(())
}

/// 处理管理员的文本命令。返回 true 表示命令已被消费。
async fn handle_admin_command(
    http: &HttpClient,
    state: &AppState,
    chat_id: i64,
    text: &str,
) -> Result<bool> {
    let mut parts = text.split_whitespace();
    let command = parts
        .next()
        .unwrap_or_default()
        .split('@')
        .next()
        .unwrap_or_default();
    match command {
        "/auth" | "/allow" => {
            let Some(arg) = parts.next() else {
                send_text(
                    http,
                    &state.config,
                    chat_id,
                    "用法：/auth <用户ID> [时长]\n时长示例：30m、2h、7d；不填则永久授权。",
                )
                .await?;
                return Ok(true);
            };
            let Ok(user_id) = arg.parse::<i64>() else {
                send_text(http, &state.config, chat_id, "用户 ID 必须是数字。").await?;
                return Ok(true);
            };
            let duration = parts.next().and_then(parse_duration);
            let grant = state.auth.authorize(user_id, duration).await?;
            send_text(
                http,
                &state.config,
                chat_id,
                &format!("已授权用户 {user_id}：{}", grant.label()),
            )
            .await?;
            Ok(true)
        }
        "/unauth" | "/revoke" | "/deny" => {
            let Some(arg) = parts.next() else {
                send_text(http, &state.config, chat_id, "用法：/unauth <用户ID>").await?;
                return Ok(true);
            };
            let Ok(user_id) = arg.parse::<i64>() else {
                send_text(http, &state.config, chat_id, "用户 ID 必须是数字。").await?;
                return Ok(true);
            };
            let removed = state.auth.revoke(user_id).await?;
            send_text(
                http,
                &state.config,
                chat_id,
                &format!(
                    "已取消用户 {user_id} 的授权{}。",
                    if removed { "" } else { "（原本未授权）" }
                ),
            )
            .await?;
            Ok(true)
        }
        "/authlist" | "/users" => {
            let grants = state.auth.list().await;
            let mode = if state.auth.whitelist_mode().await {
                "白名单模式（仅授权用户可用）"
            } else {
                "开放模式（所有用户可用，授权仅记录）"
            };
            let mut lines = vec![format!("授权列表｜{mode}｜共 {} 人", grants.len())];
            for (id, grant) in grants {
                lines.push(format!("• {id} - {}", grant.label()));
            }
            send_text(http, &state.config, chat_id, &lines.join("\n")).await?;
            Ok(true)
        }
        "/whitelist" => {
            let enabled = state.auth.toggle_whitelist().await?;
            send_text(
                http,
                &state.config,
                chat_id,
                if enabled {
                    "已开启白名单模式：仅已授权用户可使用机器人。"
                } else {
                    "已关闭白名单模式：所有用户均可使用机器人。"
                },
            )
            .await?;
            Ok(true)
        }
        _ => Ok(false),
    }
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
    let is_admin = state.config.admin_ids.contains(&owner_id);
    if let Some(text) = message.text.as_deref() {
        if text == "/admin" || text.starts_with("/admin ") {
            if is_admin {
                send_admin_menu(http, state, message.chat.id).await?;
            } else {
                send_text(
                    http,
                    &state.config,
                    message.chat.id,
                    "该命令仅限管理员使用。请先配置 ADMIN_IDS。",
                )
                .await?;
            }
            return Ok(());
        }
        // 管理员授权命令
        if is_admin && text.starts_with('/') {
            if handle_admin_command(http, state, message.chat.id, text).await? {
                return Ok(());
            }
        }
    }
    // 授权检查：白名单模式下仅允许已授权用户使用
    if !state.auth.is_allowed(owner_id).await {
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
    // 文件类型开关：被关闭的类型不生成任务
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
        if message.text.as_deref() == Some("/start") {
            let name = message
                .from
                .as_ref()
                .and_then(|u| u.first_name.as_deref())
                .unwrap_or("朋友");
            let greeting = if state.config.admin_ids.contains(&owner_id) {
                format!(
                    "你好，{name}！发送文件即可生成链接。管理员可使用 /admin 打开功能设置面板。"
                )
            } else {
                format!(
                    "你好，{name}！请发送文件、照片、音频或视频，我会为你生成在线播放和下载链接。"
                )
            };
            send_text(http, &state.config, message.chat.id, &greeting).await?;
        }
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
    let token_full = make_hash(&file_name, file_size, &mime_type, &file.file_unique_id);
    let token = state
        .index
        .unique_token(&token_full, state.config.hash_length.min(token_full.len()))
        .await;
    let archived = bot_api_call::<SentMessage>(
        http,
        &state.config,
        "copyMessage",
        &serde_json::json!({
            "chat_id": state.config.log_channel,
            "from_chat_id": message.chat.id,
            "message_id": message.message_id,
        }),
    )
    .await?;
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
    };
    state.index.insert(entry).await?;
    let encoded_file_name = urlencoding::encode(&file_name);
    let link = format!(
        "{}/stream/{}/{}",
        state.config.public_url, token, encoded_file_name
    );
    let download = format!(
        "{}/download/{}/{}",
        state.config.public_url, token, encoded_file_name
    );
    let mut reply = format!(
        "📁 <b>{}</b>\n💾 {}\n\n▶️ 在线播放\n<code>{}</code>\n⬇️ 下载\n<code>{}</code>",
        escape_html(&file_name),
        human_size(file_size),
        escape_html(&link),
        escape_html(&download)
    );
    if state.config.public_url_is_loopback() {
        reply.push_str("\n\n⚠️ PUBLIC_URL 仍是本机地址，手机等外部设备无法访问；请在 fsb.env 中改为公网地址并重启。");
    }
    let keyboard = serde_json::json!({
        "inline_keyboard": [[
            {"text": "▶️ 在线播放", "url": link},
            {"text": "⬇️ 下载", "url": download}
        ]]
    });
    send_html_with_keyboard(http, &state.config, message.chat.id, &reply, keyboard).await?;
    info!(message_id = message.message_id, archived_id = archived.message_id, %token, %file_name, file_size, "Telegram 文件已归档");
    Ok(())
}

/// 判定消息所属的文件类型键，用于按类型开关接收。
fn file_type_of(message: &IncomingMessage) -> Option<&'static str> {
    if message.document.is_some() {
        // 文档里再细分压缩包：按文件扩展名或 MIME 判断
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

async fn send_text(http: &HttpClient, config: &Config, chat_id: i64, text: &str) -> Result<()> {
    let payload = serde_json::json!({"chat_id": chat_id, "text": text});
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
    use super::human_size;

    #[test]
    fn formats_human_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.00 KB");
        assert_eq!(human_size(1712778239), "1.60 GB");
    }
}
