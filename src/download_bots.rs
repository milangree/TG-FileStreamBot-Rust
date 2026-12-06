use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use grammers_client::{Client, update::Update};
use grammers_mtsender::{InvocationError, SenderPool, UpdatesConfiguration};
use grammers_session::{
    storages::SqliteSession,
    types::{PeerId, PeerKind, PeerRef},
};
use tokio::sync::{Mutex, RwLock, watch};
use tracing::{info, warn};

const HEALTHY: u8 = 0;
const DEGRADED: u8 = 1;
const COOLING_DOWN: u8 = 2;
const WAITING_FOR_CHANNEL: u8 = 3;
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(8);

use crate::store::FileEntry;

#[derive(Clone)]
pub struct DownloadBotPool {
    workers: Arc<RwLock<Vec<Arc<DownloadWorker>>>>,
    next: Arc<AtomicUsize>,
    next_worker_id: Arc<AtomicUsize>,
    api_id: i32,
    api_hash: Arc<String>,
    session_path: Arc<PathBuf>,
    channel_id: PeerId,
    channel_username: Option<String>,
    mutation_lock: Arc<Mutex<()>>,
}

pub struct DownloadWorker {
    index: usize,
    label: String,
    client: Client,
    channel_peer: Arc<RwLock<Option<PeerRef>>>,
    available: AtomicBool,
    active: AtomicUsize,
    bot_id: i64,
    shutdown: watch::Sender<bool>,
    health: AtomicU8,
    consecutive_failures: AtomicUsize,
    last_checked_at: AtomicU64,
    cooldown_until: AtomicU64,
    updates_alive: AtomicBool,
}

#[derive(Clone, Debug)]
pub struct WorkerHealthSnapshot {
    pub bot_id: i64,
    pub worker_index: usize,
    pub label: String,
    pub status: &'static str,
    pub active: usize,
    pub consecutive_failures: usize,
    pub last_checked_at: u64,
}

#[derive(Default)]
pub struct HealthCheckSummary {
    pub outcomes: Vec<bool>,
}

impl HealthCheckSummary {
    pub fn healthy(&self) -> usize {
        self.outcomes.iter().filter(|healthy| **healthy).count()
    }

    pub fn failed(&self) -> usize {
        self.outcomes.len().saturating_sub(self.healthy())
    }
}

pub struct DownloadLease {
    worker: Arc<DownloadWorker>,
}

impl Drop for DownloadLease {
    fn drop(&mut self) {
        self.worker.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl DownloadBotPool {
    pub async fn new(
        main_client: Client,
        main_updates: grammers_client::client::UpdateStream,
        sub_tokens: &[String],
        api_id: i32,
        api_hash: &str,
        session_path: &Path,
        log_channel: i64,
        log_channel_username: Option<&str>,
    ) -> Result<Self> {
        let channel_id = PeerId::from_bot_api_dialog_id(log_channel)
            .context("LOG_CHANNEL 不是有效的 Bot API 聊天 ID")?;
        let main_channel_peer =
            resolve_channel_peer(&main_client, channel_id, log_channel_username).await;
        if main_channel_peer.is_some() {
            info!("主 Bot 已解析归档频道，可读取历史归档媒体");
        } else {
            warn!("主 Bot 暂无带访问权限的归档频道引用，历史归档媒体将在频道引用预热后可用");
        }
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let main = Arc::new(DownloadWorker {
            index: 0,
            label: "main".to_owned(),
            client: main_client.clone(),
            channel_peer: Arc::new(RwLock::new(main_channel_peer)),
            available: AtomicBool::new(true),
            active: AtomicUsize::new(0),
            bot_id: 0,
            shutdown: shutdown_tx,
            health: AtomicU8::new(if main_channel_peer.is_some() {
                HEALTHY
            } else {
                WAITING_FOR_CHANNEL
            }),
            consecutive_failures: AtomicUsize::new(0),
            last_checked_at: AtomicU64::new(unix_now_u64()),
            cooldown_until: AtomicU64::new(0),
            updates_alive: AtomicBool::new(true),
        });
        spawn_peer_cache(
            main.clone(),
            main_updates,
            channel_id,
            log_channel_username.map(str::to_owned),
            shutdown_rx,
        );

        let mut workers = vec![main];
        for (index, token) in sub_tokens.iter().enumerate() {
            let worker_index = index + 1;
            let worker_session_path = worker_session_path(session_path, token);
            let worker = match connect_worker(
                worker_index,
                token,
                api_id,
                api_hash,
                &worker_session_path,
                channel_id,
                log_channel_username,
            )
            .await
            {
                Ok(worker) => worker,
                Err(error) => {
                    warn!(worker = worker_index, %error, "子 Bot 媒体工作器初始化失败，继续使用可用工作器");
                    continue;
                }
            };
            workers.push(worker);
        }
        Ok(Self {
            workers: Arc::new(RwLock::new(workers)),
            next: Arc::new(AtomicUsize::new(0)),
            next_worker_id: Arc::new(AtomicUsize::new(sub_tokens.len() + 1)),
            api_id,
            api_hash: Arc::new(api_hash.to_owned()),
            session_path: Arc::new(session_path.to_path_buf()),
            channel_id,
            channel_username: log_channel_username.map(str::to_owned),
            mutation_lock: Arc::new(Mutex::new(())),
        })
    }

    pub async fn len(&self) -> usize {
        self.workers.read().await.len()
    }

    pub async fn worker_ids(&self) -> Vec<i64> {
        self.workers
            .read()
            .await
            .iter()
            .filter(|worker| worker.bot_id != 0)
            .map(|worker| worker.bot_id)
            .collect()
    }

    pub async fn add_worker(&self, token: &str) -> Result<i64> {
        let _mutation = self.mutation_lock.lock().await;
        let bot_id = token_bot_id(token)?;
        {
            let workers = self.workers.read().await;
            ensure!(
                !workers.iter().any(|worker| worker.bot_id == bot_id),
                "该分流 Bot 已存在"
            );
        }
        let index = self.next_worker_id.fetch_add(1, Ordering::AcqRel);
        let session_path = worker_session_path(&self.session_path, token);
        let worker = connect_worker(
            index,
            token,
            self.api_id,
            &self.api_hash,
            &session_path,
            self.channel_id,
            self.channel_username.as_deref(),
        )
        .await?;
        let mut workers = self.workers.write().await;
        ensure!(
            !workers.iter().any(|existing| existing.bot_id == bot_id),
            "该分流 Bot 已由并发操作添加"
        );
        workers.push(worker);
        Ok(bot_id)
    }

    pub async fn remove_worker(&self, bot_id: i64) -> Result<bool> {
        let _mutation = self.mutation_lock.lock().await;
        let mut workers = self.workers.write().await;
        let Some(position) = workers.iter().position(|worker| worker.bot_id == bot_id) else {
            return Ok(false);
        };
        ensure!(workers[position].index != 0, "主 Bot 媒体工作器不可删除");
        let worker = workers.remove(position);
        worker.available.store(false, Ordering::Release);
        worker.shutdown.send_replace(true);
        Ok(true)
    }

    pub async fn ready_len(&self) -> usize {
        let workers = self.workers.read().await;
        let mut ready = 0;
        for worker in workers.iter() {
            if worker.available.load(Ordering::Acquire)
                && (worker.index == 0 || worker.channel_peer.read().await.is_some())
            {
                ready += 1;
            }
        }
        ready
    }

    pub async fn check_health(&self) -> HealthCheckSummary {
        let workers = self.workers.read().await.clone();
        let mut outcomes = Vec::with_capacity(workers.len());
        for worker in workers {
            let healthy =
                match tokio::time::timeout(HEALTH_CHECK_TIMEOUT, worker.client.get_me()).await {
                    Ok(Ok(_)) => {
                        worker
                            .last_checked_at
                            .store(unix_now_u64(), Ordering::Release);
                        let now = unix_now_u64();
                        let channel_ready =
                            worker.index == 0 || worker.channel_peer.read().await.is_some();
                        let (health, available) = worker_health_state(
                            worker.updates_alive.load(Ordering::Acquire),
                            channel_ready,
                            worker.cooldown_until.load(Ordering::Acquire),
                            now,
                        );
                        worker.health.store(health, Ordering::Release);
                        worker.available.store(available, Ordering::Release);
                        if available {
                            worker.consecutive_failures.store(0, Ordering::Release);
                        }
                        available
                    }
                    Ok(Err(error)) => {
                        worker.mark_failed();
                        warn!(worker = worker.index, %error, "分流 Bot 健康检查失败");
                        false
                    }
                    Err(_) => {
                        worker.mark_failed();
                        warn!(worker = worker.index, "分流 Bot 健康检查超时");
                        false
                    }
                };
            outcomes.push(healthy);
        }
        HealthCheckSummary { outcomes }
    }

    pub async fn health_snapshot(&self) -> Vec<WorkerHealthSnapshot> {
        self.workers
            .read()
            .await
            .iter()
            .map(|worker| worker.health_snapshot())
            .collect()
    }

    pub async fn acquire(&self, entry: &FileEntry) -> Option<DownloadLease> {
        self.acquire_excluding(entry, &[]).await
    }

    pub async fn acquire_excluding(
        &self,
        entry: &FileEntry,
        excluded_bot_ids: &[i64],
    ) -> Option<DownloadLease> {
        let workers = self.workers.read().await;
        let len = workers.len();
        if len == 0 {
            return None;
        }
        let start = self.next.fetch_add(1, Ordering::Relaxed) % len;
        let mut selected: Option<Arc<DownloadWorker>> = None;
        for step in 0..len {
            let worker = &workers[(start + step) % len];
            if excluded_bot_ids.contains(&worker.bot_id) || !worker.can_serve(entry).await {
                continue;
            }
            if selected.as_ref().is_none_or(|current| {
                worker.active.load(Ordering::Acquire) < current.active.load(Ordering::Acquire)
            }) {
                selected = Some(Arc::clone(worker));
            }
        }
        let selected = selected?;
        selected.active.fetch_add(1, Ordering::AcqRel);
        Some(DownloadLease { worker: selected })
    }
}

impl DownloadWorker {
    fn mark_failed(&self) {
        let failures = self.consecutive_failures.fetch_add(1, Ordering::AcqRel) + 1;
        let cooldown = failure_cooldown_secs(failures);
        self.cooldown_until
            .store(unix_now_u64().saturating_add(cooldown), Ordering::Release);
        self.last_checked_at
            .store(unix_now_u64(), Ordering::Release);
        self.health.store(COOLING_DOWN, Ordering::Release);
        self.available.store(false, Ordering::Release);
    }

    fn health_snapshot(&self) -> WorkerHealthSnapshot {
        let health = self.health.load(Ordering::Acquire);
        let status = match health {
            HEALTHY => "运行正常",
            DEGRADED => "连接异常",
            COOLING_DOWN => "冷却中",
            WAITING_FOR_CHANNEL => "等待频道权限",
            _ => "状态未知",
        };
        WorkerHealthSnapshot {
            bot_id: self.bot_id,
            worker_index: self.index,
            label: self.label.clone(),
            status,
            active: self.active.load(Ordering::Acquire),
            consecutive_failures: self.consecutive_failures.load(Ordering::Acquire),
            last_checked_at: self.last_checked_at.load(Ordering::Acquire),
        }
    }

    async fn can_serve(&self, entry: &FileEntry) -> bool {
        if !self.available.load(Ordering::Acquire) {
            return false;
        }
        if self.index == 0
            && entry.source_message_id > 0
            && entry.source_chat_id == entry.owner_id
            && PeerId::user(entry.owner_id).is_some()
        {
            return true;
        }
        entry.channel_message_id > 0 && self.channel_peer.read().await.is_some()
    }
}

impl DownloadLease {
    pub fn client(&self) -> &Client {
        &self.worker.client
    }

    pub fn bot_id(&self) -> i64 {
        self.worker.bot_id
    }

    pub fn mark_failed(&self) {
        self.worker.mark_failed();
    }

    pub fn index(&self) -> usize {
        self.worker.index
    }

    pub fn label(&self) -> &str {
        &self.worker.label
    }

    pub async fn source(&self, entry: &FileEntry) -> Option<(PeerRef, i32)> {
        // New uploads are private-chat messages, so source_chat_id must match owner_id.
        // Invalid/legacy values fall through to the archive channel instead of being
        // interpreted as a user peer and producing a misleading CHANNEL_INVALID.
        if self.worker.index == 0
            && entry.source_message_id > 0
            && entry.source_chat_id == entry.owner_id
        {
            let peer = PeerId::user(entry.owner_id)?;
            return Some((peer.to_ambient_ref(), entry.source_message_id));
        }
        if entry.channel_message_id <= 0 {
            return None;
        }
        self.worker
            .channel_peer
            .read()
            .await
            .clone()
            .map(|peer| (peer, entry.channel_message_id))
    }
}

async fn connect_worker(
    index: usize,
    token: &str,
    api_id: i32,
    api_hash: &str,
    session_path: &Path,
    channel_id: PeerId,
    channel_username: Option<&str>,
) -> Result<Arc<DownloadWorker>> {
    let expected_bot_id = token_bot_id(token)?;
    if let Some(parent) = session_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("创建子 Bot 会话目录失败：{}", parent.display()))?;
    }
    let session = Arc::new(
        SqliteSession::open(session_path)
            .await
            .with_context(|| format!("打开子 Bot 会话失败：{}", session_path.display()))?,
    );
    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::new(session, api_id);
    tokio::spawn(async move {
        runner.run().await;
        warn!(worker = index, "子 Bot MTProto 发送器池已停止");
    });
    let client = Client::new(handle);
    if !client
        .is_authorized()
        .await
        .context("检查子 Bot Telegram 授权状态失败")?
    {
        client
            .bot_sign_in(token, api_hash)
            .await
            .context("子 Bot MTProto 登录失败")?;
    }
    // A stable token-derived session path plus this check prevents token reordering or
    // replacement from silently running the wrong Bot identity from an old SQLite file.
    let actual_bot_id = client
        .get_me()
        .await
        .context("读取子 Bot 身份失败")?
        .id()
        .bare_id()
        .context("子 Bot 身份不是用户")?;
    ensure!(
        actual_bot_id == expected_bot_id,
        "子 Bot 会话身份与令牌不匹配：期望 {expected_bot_id}，实际 {actual_bot_id}"
    );
    info!(worker = index, bot_id = actual_bot_id, "子 Bot 身份已校验");

    // Resolve the archive channel immediately when the child session has access to it.
    // If Telegram does not return an access hash yet, the filtered update stream below
    // will warm the session on a later archive message without handling Bot API events.
    let channel_peer = resolve_channel_peer(&client, channel_id, channel_username).await;
    if channel_peer.is_some() {
        info!(worker = index, "子 Bot 已解析归档频道，可立即承接媒体任务");
    } else {
        info!(
            worker = index,
            "子 Bot 暂无归档频道引用，等待归档频道更新预热"
        );
    }
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = Arc::new(DownloadWorker {
        index,
        label: format!("sub-{index}"),
        client: client.clone(),
        channel_peer: Arc::new(RwLock::new(channel_peer)),
        available: AtomicBool::new(true),
        active: AtomicUsize::new(0),
        bot_id: actual_bot_id,
        shutdown: shutdown_tx,
        health: AtomicU8::new(if channel_peer.is_some() {
            HEALTHY
        } else {
            WAITING_FOR_CHANNEL
        }),
        consecutive_failures: AtomicUsize::new(0),
        last_checked_at: AtomicU64::new(unix_now_u64()),
        cooldown_until: AtomicU64::new(0),
        updates_alive: AtomicBool::new(true),
    });
    let update_stream = client
        .stream_updates(updates, UpdatesConfiguration { catch_up: true })
        .await
        .map_err(|error| anyhow::anyhow!("启动子 Bot 媒体工作器更新流失败：{error}"))?;
    spawn_peer_cache(
        worker.clone(),
        update_stream,
        channel_id,
        channel_username.map(str::to_owned),
        shutdown_rx,
    );
    info!(
        worker = index,
        "子 Bot 媒体工作器已连接，等待归档频道上下文"
    );
    Ok(worker)
}

pub(crate) fn worker_health_state(
    updates_alive: bool,
    channel_ready: bool,
    cooldown_until: u64,
    now: u64,
) -> (u8, bool) {
    if !updates_alive {
        (DEGRADED, false)
    } else if !channel_ready {
        (WAITING_FOR_CHANNEL, false)
    } else if cooldown_until > now {
        (COOLING_DOWN, false)
    } else {
        (HEALTHY, true)
    }
}

pub(crate) fn failure_cooldown_secs(consecutive_failures: usize) -> u64 {
    let exponent = consecutive_failures.saturating_sub(1).min(5) as u32;
    15u64.saturating_mul(1u64 << exponent).min(300)
}

fn unix_now_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

pub(crate) fn token_bot_id(token: &str) -> Result<i64> {
    let (id, _) = token
        .split_once(':')
        .context("子 Bot 令牌格式无效，缺少 bot id")?;
    let id = id.parse::<i64>().context("子 Bot 令牌中的 bot id 无效")?;
    ensure!(id > 0, "子 Bot 令牌中的 bot id 必须为正数");
    Ok(id)
}

async fn resolve_channel_peer(
    client: &Client,
    channel_id: PeerId,
    channel_username: Option<&str>,
) -> Option<PeerRef> {
    if let Some(peer_ref) = resolve_numeric_channel_peer(client, channel_id).await {
        return Some(peer_ref);
    }
    let Some(username) = channel_username else {
        warn!("归档频道暂未解析成功，未配置 LOG_CHANNEL_USERNAME，将等待频道更新预热");
        return None;
    };
    match client.resolve_username(username).await {
        Ok(Some(peer)) => match peer.to_ref().await {
            Ok(Some(peer_ref)) if valid_channel_peer(peer_ref, channel_id) => {
                info!(username, "已通过 LOG_CHANNEL_USERNAME 解析归档频道");
                return Some(peer_ref);
            }
            Ok(Some(peer_ref)) => {
                warn!(
                    username,
                    peer_id = ?peer_ref.id,
                    access_hash = peer_ref.auth.hash(),
                    "LOG_CHANNEL_USERNAME 与 LOG_CHANNEL 不匹配或缺少有效 access_hash"
                );
                return None;
            }
            Ok(None) => {
                warn!(username, "LOG_CHANNEL_USERNAME 解析后未获得可用频道引用");
                return None;
            }
            Err(error) => {
                warn!(username, %error, "LOG_CHANNEL_USERNAME 转换频道引用失败");
                return None;
            }
        },
        Ok(None) => warn!(username, "LOG_CHANNEL_USERNAME 不存在"),
        Err(error) => warn!(username, %error, "LOG_CHANNEL_USERNAME 解析失败"),
    }
    None
}

async fn resolve_numeric_channel_peer(client: &Client, channel_id: PeerId) -> Option<PeerRef> {
    match client.resolve_peer(channel_id.to_ambient_ref()).await {
        Ok(peer) => match peer.to_ref().await {
            Ok(Some(peer_ref)) if valid_channel_peer(peer_ref, channel_id) => Some(peer_ref),
            Ok(Some(peer_ref)) => {
                warn!(
                    peer_id = ?peer_ref.id,
                    access_hash = peer_ref.auth.hash(),
                    "归档频道引用缺少有效 access_hash，尝试其它解析方式"
                );
                None
            }
            Ok(None) => {
                warn!("解析归档频道后未获得可用引用");
                None
            }
            Err(error) => {
                warn!(%error, "转换归档频道引用失败");
                None
            }
        },
        Err(error) => {
            warn!(%error, "按 LOG_CHANNEL 数字 ID 解析归档频道失败");
            None
        }
    }
}

fn valid_channel_peer(peer: PeerRef, expected_id: PeerId) -> bool {
    peer.id == expected_id && peer.id.kind() == PeerKind::Channel && peer.auth.hash() != 0
}

fn spawn_peer_cache(
    worker: Arc<DownloadWorker>,
    mut stream: grammers_client::client::UpdateStream,
    channel_id: PeerId,
    channel_username: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        if let Err(error) = stream.sync_update_state().await {
            warn!(worker = worker.index, %error, "初始化媒体工作器更新状态失败");
        }
        let mut sync_tick = tokio::time::interval(Duration::from_secs(60));
        sync_tick.tick().await;
        loop {
            let result = tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                    continue;
                }
                _ = sync_tick.tick() => {
                    if let Err(error) = stream.sync_update_state().await {
                        warn!(worker = worker.index, %error, "同步媒体工作器更新状态失败");
                    }
                    if worker.channel_peer.read().await.is_none()
                        && let Some(peer) = resolve_channel_peer(
                            &worker.client,
                            channel_id,
                            channel_username.as_deref(),
                        )
                        .await
                    {
                        *worker.channel_peer.write().await = Some(peer);
                        info!(worker = worker.index, "媒体工作器重试解析归档频道后已就绪");
                    }
                    continue;
                }
                result = stream.next() => result,
            };
            let update = match result {
                Ok(update) => update,
                Err(InvocationError::Dropped(reason)) => {
                    worker.updates_alive.store(false, Ordering::Release);
                    worker.mark_failed();
                    warn!(
                        worker = worker.index,
                        reason,
                        "媒体工作器更新流已关闭；子 Bot 标记为不可用，主 Bot 保留媒体读取能力"
                    );
                    break;
                }
                Err(error) => {
                    worker.updates_alive.store(false, Ordering::Release);
                    worker.mark_failed();
                    warn!(
                        worker = worker.index,
                        %error,
                        "媒体工作器更新流发生错误；子 Bot 标记为不可用，主 Bot 保留媒体读取能力"
                    );
                    break;
                }
            };
            match update {
                Update::NewMessage(message) | Update::MessageEdited(message)
                    if message.peer_id() == channel_id =>
                {
                    match message.peer_ref().await {
                        Ok(Some(peer)) if valid_channel_peer(peer, channel_id) => {
                            *worker.channel_peer.write().await = Some(peer);
                            info!(
                                worker = worker.index,
                                "媒体工作器已就绪，可读取归档频道文件"
                            );
                        }
                        Ok(Some(peer)) => {
                            warn!(
                                worker = worker.index,
                                peer_id = ?peer.id,
                                access_hash = peer.auth.hash(),
                                "收到的归档频道引用无效，继续等待有效引用"
                            );
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!(worker = worker.index, %error, "缓存归档频道引用失败")
                        }
                    }
                }
                _ => {}
            }
        }
    });
}

fn worker_session_path(base: &Path, token: &str) -> PathBuf {
    let token_hash = format!("{:x}", md5::compute(token.as_bytes()));
    let suffix = &token_hash[..16];
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".worker-{suffix}"));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::{
        COOLING_DOWN, DEGRADED, HEALTHY, WAITING_FOR_CHANNEL, failure_cooldown_secs, token_bot_id,
        worker_health_state, worker_session_path,
    };
    use std::path::Path;

    #[test]
    fn health_state_requires_live_updates_channel_and_elapsed_cooldown() {
        assert_eq!(worker_health_state(false, true, 0, 100), (DEGRADED, false));
        assert_eq!(
            worker_health_state(true, false, 0, 100),
            (WAITING_FOR_CHANNEL, false)
        );
        assert_eq!(
            worker_health_state(true, true, 101, 100),
            (COOLING_DOWN, false)
        );
        assert_eq!(worker_health_state(true, true, 100, 100), (HEALTHY, true));
    }

    #[test]
    fn worker_failure_cooldown_grows_and_caps() {
        assert_eq!(failure_cooldown_secs(0), 15);
        assert_eq!(failure_cooldown_secs(1), 15);
        assert_eq!(failure_cooldown_secs(2), 30);
        assert_eq!(failure_cooldown_secs(20), 300);
    }

    #[test]
    fn token_identity_is_parsed_without_logging_secret() {
        assert_eq!(token_bot_id("12345:secret").unwrap(), 12345);
        assert!(token_bot_id("bad-token").is_err());
        assert!(token_bot_id("0:secret").is_err());
    }

    #[test]
    fn worker_session_path_is_stable_and_token_specific() {
        let base = Path::new("data/bot.session");
        let first = worker_session_path(base, "12345:one");
        assert_eq!(first, worker_session_path(base, "12345:one"));
        assert_ne!(first, worker_session_path(base, "12345:two"));
        assert!(first.to_string_lossy().contains(".worker-"));
    }
}
