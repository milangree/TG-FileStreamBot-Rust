mod admin;
mod auth;
mod backup;
mod bot;
mod config;
mod store;
mod streaming;

use admin::{AdminControl, AdminSettings};
use anyhow::{Context, Result};
use auth::AuthControl;
use config::Config;
use grammers_client::Client;
use grammers_mtsender::SenderPool;
use grammers_session::{
    storages::SqliteSession,
    types::{PeerId, PeerRef},
};
use std::{
    collections::HashMap,
    sync::{Arc, atomic::AtomicUsize},
};
use store::FileIndex;
use tokio::sync::RwLock;
use tracing::info;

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
    pub log_peer: PeerRef,
    pub index: FileIndex,
    pub admin: AdminControl,
    pub auth: AuthControl,
    pub stream_gate: Arc<tokio::sync::Mutex<()>>,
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
    let log_peer = PeerId::from_bot_api_dialog_id(config.log_channel)
        .context("LOG_CHANNEL 不是有效的 Bot API 对话 ID")?
        .to_ambient_ref();
    let index = FileIndex::open(&config.index_path).await?;
    let admin = AdminControl::open(
        config.admin_settings_path.clone(),
        AdminSettings {
            stream_concurrency: config.stream_concurrency,
            stream_timeout_sec: config.stream_timeout.as_secs(),
            stream_max_retries: config.stream_max_retries,
            ..AdminSettings::default()
        },
    )
    .await?;
    let auth = AuthControl::open(
        config.auth_settings_path.clone(),
        &config.allowed_users,
        &config.admin_ids,
    )
    .await?;
    let state = AppState {
        stream_gate: Arc::new(tokio::sync::Mutex::new(())),
        stream_active: Arc::new(AtomicUsize::new(0)),
        config: config.clone(),
        client: client.clone(),
        log_peer,
        index,
        admin,
        auth,
        pending: Arc::new(RwLock::new(HashMap::new())),
    };

    let bot_state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = bot::poll(bot_state).await {
            tracing::error!(%error, "Bot API 长轮询已停止");
        }
    });
    tokio::spawn(async move {
        let mut stream = match client
            .stream_updates(
                updates,
                grammers_mtsender::UpdatesConfiguration { catch_up: true },
            )
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                tracing::error!(%error, "启动 MTProto 更新流失败");
                return;
            }
        };
        loop {
            match stream.next().await {
                Ok(_update) => {}
                Err(error) => {
                    tracing::warn!(%error, "MTProto 更新流发生错误");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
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
