mod admin;
mod auth;
mod backup;
mod bot;
mod config;
mod download_bots;
mod metrics;
mod store;
mod streaming;

use admin::{AdminControl, AdminSettings, ManagedDownloadBot};
use anyhow::{Context, Result, ensure};
use auth::AuthControl;
use config::Config;
use download_bots::{DownloadBotPool, token_bot_id};
use grammers_client::Client;
use grammers_mtsender::SenderPool;
use grammers_session::storages::SqliteSession;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use store::FileIndex;
use tokio::sync::RwLock;
use tracing::{error, info};

/// 管理员对话式输入状态：点击按钮后，下一条文本消息按此状态解析。
#[derive(Clone, Debug)]
pub enum PendingInput {
    /// 授权：下一条文本为用户 ID（可跟时长）
    Authorize,
    /// 取消授权
    Revoke,
    /// 管理员设置，随后输入对应值
    Setting(String),
    /// 新分流 Bot 的令牌
    AddDownloadBot,
    /// 输入目标群组/频道 chat_id
    SetWorkerTargetChat(i64),
    /// 删除分流 Bot ID
    RemoveDownloadBot,
    /// 查看文件链接的访问摘要
    LinkAccess,
    /// 撤销文件链接
    LinkRevoke,
    /// 恢复文件链接
    LinkRestore,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub client: Client,
    pub index: FileIndex,
    pub admin: AdminControl,
    pub auth: AuthControl,
    pub download_bots: DownloadBotPool,
    pub metrics: Arc<metrics::Metrics>,
    pub stream_active: Arc<streaming::StreamTracker>,
    pub pending: Arc<RwLock<HashMap<i64, PendingInput>>>,
}

#[cfg(unix)]
fn restrict_process_file_creation() {
    unsafe extern "C" {
        fn umask(mask: u32) -> u32;
    }

    // Persisted admin settings contain Bot credentials; default every newly created file to owner-only.
    let _previous_mask = unsafe { umask(0o077) };
}

#[cfg(not(unix))]
fn restrict_process_file_creation() {}

#[cfg(unix)]
async fn secure_admin_settings_file(path: &std::path::Path) -> Result<()> {
    use std::{fs::Permissions, os::unix::fs::PermissionsExt};

    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "管理员设置路径必须是普通文件"
            );
            tokio::fs::set_permissions(path, Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("限制管理员设置文件权限失败：{}", path.display()))?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("读取管理员设置文件状态失败：{}", path.display()))
        }
    }
}

#[cfg(not(unix))]
async fn secure_admin_settings_file(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    restrict_process_file_creation();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let config = Arc::new(Config::from_env()?);
    secure_admin_settings_file(&config.admin_settings_path).await?;
    let admin_settings_tmp = config.admin_settings_path.with_extension("json.tmp");
    secure_admin_settings_file(&admin_settings_tmp).await?;
    if config.public_url_is_loopback() {
        tracing::warn!(
            public_url = %config.public_url,
            "PUBLIC_URL 指向本机地址，生成的在线播放/下载链接只能在服务器本机访问；请改为公网可访问地址"
        );
    }
    if let Some(parent) = config.session_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // 清理历史遗留的备份文件，避免长期累积占用磁盘
    if let Some(dir) = config.index_path.parent() {
        backup::prune_backups(dir, "files.json").await;
        backup::prune_backups(dir, "auth.json").await;
        backup::prune_backups(dir, "admin-settings.json").await;
    }
    let session = Arc::new(
        SqliteSession::open(&config.session_path)
            .await
            .context("打开 Telegram 会话失败")?,
    );
    let pool = SenderPool::new(session, config.api_id);
    let SenderPool {
        runner,
        handle,
        updates,
    } = pool;
    tokio::spawn(async move {
        runner.run().await;
        tracing::warn!("MTProto 发送器池已停止");
    });
    let client = Client::new(handle);
    if !client
        .is_authorized()
        .await
        .context("检查 Telegram 授权状态失败")?
    {
        client
            .bot_sign_in(&config.bot_token, &config.api_hash)
            .await
            .context("通过 MTProto 登录 Telegram 机器人失败")?;
    }
    let expected_bot_id = token_bot_id(&config.bot_token)?;
    let actual_bot_id = client
        .get_me()
        .await
        .context("读取主 Bot 身份失败")?
        .id()
        .bare_id()
        .context("主 Bot 身份不是用户")?;
    ensure!(
        actual_bot_id == expected_bot_id,
        "主 Bot 会话身份与令牌不匹配：期望 {expected_bot_id}，实际 {actual_bot_id}"
    );
    info!(bot_id = actual_bot_id, "主 Bot 身份已校验");
    let main_update_stream = client
        .stream_updates(
            updates,
            grammers_mtsender::UpdatesConfiguration { catch_up: true },
        )
        .await
        .map_err(|error| anyhow::anyhow!("启动主 Bot 媒体工作器更新流失败：{error}"))?;
    let defaults = AdminSettings {
        stream_concurrency: config.stream_concurrency,
        stream_timeout_sec: config.stream_timeout.as_secs(),
        stream_max_retries: config.stream_max_retries,
        stream_chunk_size_bytes: config.stream_chunk_size_bytes,
        hash_length: config.hash_length,
        signing_ttl_sec: config.signing_ttl_sec,
        signing_bind_user: config.signing_bind_user,
        allow_legacy_links: config.allow_legacy_links,
        per_user_stream_limit: config.per_user_stream_limit,
        per_user_upload_limit: config.per_user_upload_limit,
        daily_upload_count_limit: config.daily_upload_count_limit,
        daily_upload_bytes_limit: config.daily_upload_bytes_limit,
        file_expiry_sec: config.file_expiry_sec,
        ..AdminSettings::default()
    };
    secure_admin_settings_file(&config.admin_settings_path).await?;
    let admin = AdminControl::open(config.admin_settings_path.clone(), defaults).await?;
    let effective_settings = admin.snapshot().await;
    let mut configured_workers = Vec::new();
    let mut known_worker_ids = std::collections::HashSet::new();
    for bot in &effective_settings.download_bots {
        if effective_settings
            .disabled_download_bot_ids
            .contains(&bot.bot_id)
        {
            continue;
        }
        let token_id = crate::download_bots::token_bot_id(&bot.token)?;
        ensure!(
            token_id == bot.bot_id,
            "管理员设置中的分流 Bot ID 与令牌身份不匹配"
        );
        if known_worker_ids.insert(bot.bot_id) {
            configured_workers.push(bot.token.clone());
        }
    }
    for token in &config.download_bot_tokens {
        let bot_id = crate::download_bots::token_bot_id(token)?;
        if !effective_settings
            .disabled_download_bot_ids
            .contains(&bot_id)
            && known_worker_ids.insert(bot_id)
        {
            configured_workers.push(token.clone());
        }
    }
    let persisted_worker_ids = effective_settings
        .download_bots
        .iter()
        .map(|bot| bot.bot_id)
        .collect::<std::collections::HashSet<_>>();
    for token in &configured_workers {
        let bot_id = crate::download_bots::token_bot_id(token)?;
        if !persisted_worker_ids.contains(&bot_id) {
            admin
                .upsert_download_bot(ManagedDownloadBot {
                    bot_id,
                    token: token.clone(),
                    target_chat_id: None,
                })
                .await?;
        }
    }
    let download_bots = DownloadBotPool::new(
        client.clone(),
        main_update_stream,
        &configured_workers,
        config.api_id,
        &config.api_hash,
        &config.session_path,
        config.log_channel,
        config.log_channel_username.as_deref(),
    )
    .await?;
    let media_workers = download_bots.len().await;
    let media_workers_ready = download_bots.ready_len().await;
    info!(
        media_workers,
        media_workers_ready, "主 Bot 与子 Bot 媒体工作器已初始化"
    );
    if media_workers_ready < media_workers {
        tracing::warn!(
            media_workers,
            media_workers_ready,
            "部分媒体工作器尚未获得归档频道引用，将不会被分配任务"
        );
    }
    let index = FileIndex::open(&config.index_path).await?;
    let startup_now = unix_now();
    let (entries_removed, archives_deleted) =
        bot::cleanup_expired_archives(&index, &config, startup_now).await?;
    info!(
        entries_removed,
        archives_deleted,
        now = startup_now,
        "启动时清理过期索引条目与频道归档"
    );
    let audit_index = index.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(error) = audit_index.flush_access().await {
                error!(%error, "定期保存文件访问摘要失败");
            }
        }
    });
    let cleanup_index = index.clone();
    let cleanup_config = config.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10 * 60));
        interval.tick().await;
        loop {
            interval.tick().await;
            let now = unix_now();
            match bot::cleanup_expired_archives(&cleanup_index, &cleanup_config, now).await {
                Ok((entries_removed, archives_deleted)) => {
                    let reservations_removed = cleanup_index.cleanup_expired_reservations().await;
                    info!(
                        entries_removed,
                        archives_deleted,
                        reservations_removed,
                        now,
                        "定期清理过期索引条目、频道归档与 token 预留"
                    );
                }
                Err(error) => error!(%error, now, "定期清理过期文件索引与频道归档失败"),
            }
        }
    });
    let effective_settings = admin.snapshot().await;
    info!(
        source = admin.settings_source(),
        chunk_size_bytes = effective_settings.stream_chunk_size_bytes,
        max_concurrency = effective_settings.stream_concurrency,
        timeout_sec = effective_settings.stream_timeout_sec,
        max_retries = effective_settings.stream_max_retries,
        "已加载流媒体设置"
    );
    let auth = AuthControl::open(
        config.auth_settings_path.clone(),
        &config.allowed_users,
        &config.admin_ids,
    )
    .await?;
    let metrics = Arc::new(metrics::Metrics::default());
    let health_bots = download_bots.clone();
    let health_metrics = Arc::clone(&metrics);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            let summary = health_bots.check_health().await;
            for healthy in &summary.outcomes {
                health_metrics.record_worker_health_check(*healthy);
            }
            info!(
                workers = summary.outcomes.len(),
                healthy = summary.healthy(),
                failed = summary.failed(),
                "媒体工作器健康检查完成"
            );
        }
    });
    let state = AppState {
        metrics,
        stream_active: Arc::new(streaming::StreamTracker::new()),
        config: config.clone(),
        client: client.clone(),
        index,
        admin,
        auth,
        download_bots,
        pending: Arc::new(RwLock::new(HashMap::new())),
    };

    let bot_state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = bot::poll(bot_state).await {
            tracing::error!(%error, "Bot API 长轮询已停止");
        }
    });
    let final_audit_index = state.index.clone();
    let app = streaming::router(state);
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .context("绑定 HTTP 监听器失败")?;
    info!(address = %config.bind, public_url = %config.public_url, "文件流服务已就绪");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    final_audit_index
        .flush_access()
        .await
        .context("保存文件访问摘要失败")?;
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        let _ = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("安装 SIGTERM 信号处理器")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
}
