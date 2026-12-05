mod admin;
mod auth;
mod backup;
mod bot;
mod config;
mod download_bots;
mod metrics;
mod store;
mod streaming;

use admin::{AdminControl, AdminSettings};
use anyhow::{Context, Result, ensure};
use auth::AuthControl;
use config::Config;
use download_bots::{DownloadBotPool, token_bot_id};
use grammers_client::Client;
use grammers_mtsender::SenderPool;
use grammers_session::storages::SqliteSession;
use std::{
    collections::HashMap,
    sync::{Arc, atomic::AtomicUsize},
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
    pub stream_active: Arc<AtomicUsize>,
    pub pending: Arc<RwLock<HashMap<i64, PendingInput>>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let config = Arc::new(Config::from_env()?);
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
    let download_bots = DownloadBotPool::new(
        client.clone(),
        main_update_stream,
        &config.download_bot_tokens,
        config.api_id,
        &config.api_hash,
        &config.session_path,
        config.log_channel,
        config.log_channel_username.as_deref(),
    )
    .await?;
    let media_workers = download_bots.len();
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
    let admin = AdminControl::open(
        config.admin_settings_path.clone(),
        AdminSettings {
            stream_concurrency: config.stream_concurrency,
            stream_timeout_sec: config.stream_timeout.as_secs(),
            stream_max_retries: config.stream_max_retries,
            stream_chunk_size_bytes: config.stream_chunk_size_bytes,
            ..AdminSettings::default()
        },
    )
    .await?;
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
    let state = AppState {
        metrics,
        stream_active: Arc::new(AtomicUsize::new(0)),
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
    let app = streaming::router(state);
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .context("绑定 HTTP 监听器失败")?;
    info!(address = %config.bind, public_url = %config.public_url, "文件流服务已就绪");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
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
