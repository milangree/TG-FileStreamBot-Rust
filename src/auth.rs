use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{fs, sync::RwLock};

use crate::{admin::AdminSettings, config::Config};

type HmacSha256 = Hmac<Sha256>;

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn human_duration(seconds: i64) -> String {
    if seconds <= 0 {
        return "已过期".to_owned();
    }
    let days = seconds / 86400;
    if days > 0 {
        return format!("{days} 天");
    }
    let hours = seconds / 3600;
    if hours > 0 {
        return format!("{hours} 小时");
    }
    let minutes = seconds / 60;
    if minutes > 0 {
        return format!("{minutes} 分钟");
    }
    format!("{seconds} 秒")
}

/// 单个用户的授权结果。永久授权为 Permanent，限时授权记录到期时间戳。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    Permanent,
    ExpiresAt(i64),
}

impl Grant {
    pub fn label(&self) -> String {
        match self {
            Grant::Permanent => "永久".to_owned(),
            Grant::ExpiresAt(ts) => {
                format!("剩余 {}", human_duration(ts.saturating_sub(now_sec())))
            }
        }
    }

    pub fn active(&self) -> bool {
        match self {
            Grant::Permanent => true,
            Grant::ExpiresAt(ts) => *ts > now_sec(),
        }
    }
}

#[derive(Clone)]
pub struct AuthControl {
    path: PathBuf,
    store: Arc<RwLock<AuthStore>>,
    // Serializes snapshots so concurrent updates cannot overwrite newer JSON with stale data.
    persist_lock: Arc<tokio::sync::Mutex<()>>,
    quota: Arc<Mutex<HashMap<i64, UserQuota>>>,
}

/// Signed-link verifier and issuer. The payload is `token|expires_at|user_id`;
/// the user component is empty unless user binding is enabled.
#[derive(Clone)]
pub struct LinkSigner {
    secret: Arc<Vec<u8>>,
    ttl_sec: u64,
    bind_user: bool,
    allow_legacy_links: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedLink {
    pub expires_at: i64,
    pub signature: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkVerification {
    Valid,
    Legacy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    MissingSignature,
    MissingExpiry,
    MissingBoundUser,
    InvalidExpiry,
    Expired,
    InvalidSignature,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingSignature => "缺少链接签名",
            Self::MissingExpiry => "缺少链接过期时间",
            Self::MissingBoundUser => "签名链接需要用户绑定信息",
            Self::InvalidExpiry => "链接过期时间无效",
            Self::Expired => "链接已过期",
            Self::InvalidSignature => "链接签名无效",
        };
        f.write_str(message)
    }
}

impl std::error::Error for LinkError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaError {
    StreamConcurrency { limit: usize },
    UploadConcurrency { limit: usize },
    DailyUploadCount { limit: u64 },
    DailyUploadBytes { limit: u64 },
}

impl fmt::Display for QuotaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StreamConcurrency { limit } => {
                write!(f, "在线播放并发数已达到上限 ({limit})")
            }
            Self::UploadConcurrency { limit } => {
                write!(f, "上传并发数已达到上限 ({limit})")
            }
            Self::DailyUploadCount { limit } => {
                write!(f, "今日上传次数已达到上限 ({limit})")
            }
            Self::DailyUploadBytes { limit } => {
                write!(f, "今日上传容量已达到上限 ({limit} 字节)")
            }
        }
    }
}

impl std::error::Error for QuotaError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuotaSnapshot {
    pub day: i64,
    pub active_streams: usize,
    pub active_uploads: usize,
    pub daily_upload_count: u64,
    pub daily_upload_bytes: u64,
}

#[derive(Debug, Default)]
struct UserQuota {
    day: i64,
    active_streams: usize,
    active_uploads: usize,
    daily_upload_count: u64,
    daily_upload_bytes: u64,
}

/// A stream concurrency lease. Dropping it releases the user's active slot.
pub struct StreamPermit {
    quota: Arc<Mutex<HashMap<i64, UserQuota>>>,
    user_id: i64,
    released: bool,
}

/// An upload lease. `commit` keeps daily usage; dropping an uncommitted lease rolls it back.
pub struct UploadPermit {
    quota: Arc<Mutex<HashMap<i64, UserQuota>>>,
    user_id: i64,
    day: i64,
    bytes: u64,
    committed: bool,
}

impl LinkSigner {
    /// Per-user link behavior is read from the persisted admin snapshot; the HMAC secret stays private config.
    pub fn from_settings(secret: Option<&str>, settings: &AdminSettings) -> Option<Self> {
        secret.filter(|value| !value.is_empty()).map(|secret| Self {
            secret: Arc::new(secret.as_bytes().to_vec()),
            ttl_sec: settings.signing_ttl_sec.max(1),
            bind_user: settings.signing_bind_user,
            allow_legacy_links: settings.allow_legacy_links,
        })
    }

    #[cfg(test)]
    pub fn new(
        secret: impl AsRef<[u8]>,
        ttl_sec: u64,
        bind_user: bool,
        allow_legacy_links: bool,
    ) -> Result<Self, LinkError> {
        if secret.as_ref().is_empty() || ttl_sec == 0 {
            return Err(LinkError::InvalidSignature);
        }
        Ok(Self {
            secret: Arc::new(secret.as_ref().to_vec()),
            ttl_sec,
            bind_user,
            allow_legacy_links,
        })
    }

    pub fn binds_user(&self) -> bool {
        self.bind_user
    }

    pub fn issue(&self, token: &str, user_id: Option<i64>) -> Result<SignedLink, LinkError> {
        self.issue_at(token, user_id, now_sec())
    }

    pub fn issue_at(
        &self,
        token: &str,
        user_id: Option<i64>,
        now: i64,
    ) -> Result<SignedLink, LinkError> {
        if self.bind_user && user_id.is_none() {
            return Err(LinkError::MissingBoundUser);
        }
        let expires_at = now.saturating_add(self.ttl_sec.min(i64::MAX as u64) as i64);
        let signature = self.signature(token, expires_at, user_id);
        Ok(SignedLink {
            expires_at,
            signature,
        })
    }

    pub fn verify(
        &self,
        token: &str,
        expires_at: Option<&str>,
        signature: Option<&str>,
        user_id: Option<i64>,
    ) -> Result<LinkVerification, LinkError> {
        self.verify_at(token, expires_at, signature, user_id, now_sec())
    }

    pub fn verify_at(
        &self,
        token: &str,
        expires_at: Option<&str>,
        signature: Option<&str>,
        user_id: Option<i64>,
        now: i64,
    ) -> Result<LinkVerification, LinkError> {
        let (Some(expires_raw), Some(signature)) = (expires_at, signature) else {
            if expires_at.is_none() && signature.is_none() && self.allow_legacy_links {
                return Ok(LinkVerification::Legacy);
            }
            return if expires_at.is_none() {
                Err(LinkError::MissingExpiry)
            } else {
                Err(LinkError::MissingSignature)
            };
        };
        let expires_at = expires_raw
            .parse::<i64>()
            .map_err(|_| LinkError::InvalidExpiry)?;
        if expires_at <= now {
            return Err(LinkError::Expired);
        }
        if self.bind_user && user_id.is_none() {
            return Err(LinkError::MissingBoundUser);
        }
        let expected = self.signature(token, expires_at, user_id);
        if !constant_time_hex_eq(signature, &expected) {
            return Err(LinkError::InvalidSignature);
        }
        Ok(LinkVerification::Valid)
    }

    fn signature(&self, token: &str, expires_at: i64, user_id: Option<i64>) -> String {
        let bound_user = if self.bind_user {
            user_id.map(|id| id.to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let payload = format!("{token}|{expires_at}|{bound_user}");
        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .expect("HMAC accepts keys of any non-zero length");
        mac.update(payload.as_bytes());
        hex_encode(&mac.finalize().into_bytes())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn constant_time_hex_eq(actual: &str, expected: &str) -> bool {
    if actual.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in actual.bytes().zip(expected.bytes()) {
        diff |= left ^ right;
    }
    diff == 0
}

fn lock_quota(quota: &Mutex<HashMap<i64, UserQuota>>) -> MutexGuard<'_, HashMap<i64, UserQuota>> {
    quota
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn utc_day(now: i64) -> i64 {
    now.div_euclid(86_400)
}

fn rotate_day(entry: &mut UserQuota, day: i64) {
    if entry.day != day {
        entry.day = day;
        entry.daily_upload_count = 0;
        entry.daily_upload_bytes = 0;
    }
}

impl StreamPermit {
    pub fn release(mut self) {
        self.released = true;
        let mut quotas = lock_quota(&self.quota);
        if let Some(entry) = quotas.get_mut(&self.user_id) {
            entry.active_streams = entry.active_streams.saturating_sub(1);
        }
    }
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut quotas = lock_quota(&self.quota);
        if let Some(entry) = quotas.get_mut(&self.user_id) {
            entry.active_streams = entry.active_streams.saturating_sub(1);
        }
    }
}

impl UploadPermit {
    pub fn commit(mut self) {
        self.committed = true;
        let mut quotas = lock_quota(&self.quota);
        if let Some(entry) = quotas.get_mut(&self.user_id) {
            entry.active_uploads = entry.active_uploads.saturating_sub(1);
        }
    }

    pub fn release(mut self) {
        if !self.committed {
            self.release_uncommitted();
            self.committed = true;
        }
    }

    fn release_uncommitted(&mut self) {
        let mut quotas = lock_quota(&self.quota);
        if let Some(entry) = quotas.get_mut(&self.user_id) {
            entry.active_uploads = entry.active_uploads.saturating_sub(1);
            if entry.day == self.day {
                entry.daily_upload_count = entry.daily_upload_count.saturating_sub(1);
                entry.daily_upload_bytes = entry.daily_upload_bytes.saturating_sub(self.bytes);
            }
        }
    }
}

impl Drop for UploadPermit {
    fn drop(&mut self) {
        if !self.committed {
            self.release_uncommitted();
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthStore {
    /// user_id -> 到期 Unix 秒；None 表示永久授权
    pub users: HashMap<i64, Option<i64>>,
    /// true = 仅授权用户可用；false = 所有用户可用
    pub whitelist_mode: bool,
    /// user_id -> 展示用的用户名与姓名，便于在授权列表中辨识
    #[serde(default)]
    pub profiles: HashMap<i64, UserProfile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
}

impl UserProfile {
    pub fn label(&self, user_id: i64) -> String {
        let name = self
            .first_name
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or("未知姓名");
        match self.username.as_deref().filter(|value| !value.is_empty()) {
            Some(username) => format!("{user_id} @{username} {name}"),
            None => format!("{user_id} {name}"),
        }
    }
}

impl Default for AuthStore {
    fn default() -> Self {
        Self {
            users: HashMap::new(),
            whitelist_mode: false,
            profiles: HashMap::new(),
        }
    }
}

impl AuthControl {
    pub async fn open(
        path: PathBuf,
        initial_users: &HashSet<i64>,
        admin_ids: &HashSet<i64>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建授权数据目录失败：{}", parent.display()))?;
        }
        let (store, changed) = match fs::read(&path).await {
            Ok(bytes) => {
                let mut store: AuthStore = serde_json::from_slice(&bytes)
                    .with_context(|| format!("解析授权数据失败：{}", path.display()))?;
                // 管理员始终拥有永久授权
                let mut changed = false;
                for id in admin_ids {
                    if store.users.get(id) != Some(&None) {
                        store.users.insert(*id, None);
                        changed = true;
                    }
                }
                (store, changed)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut store = AuthStore::default();
                // 管理员与白名单用户默认永久授权
                for id in initial_users.iter().chain(admin_ids.iter()) {
                    store.users.insert(*id, None);
                }
                // 兼容原 ALLOWED_USERS 行为：配置了名单时默认开启白名单
                store.whitelist_mode = !initial_users.is_empty();
                (store, true)
            }
            Err(error) => {
                return Err(error).with_context(|| format!("读取授权数据失败：{}", path.display()));
            }
        };
        let control = Self {
            path,
            store: Arc::new(RwLock::new(store)),
            persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            quota: Arc::new(Mutex::new(HashMap::new())),
        };
        if changed {
            let snapshot = control.store.read().await.clone();
            control.persist(&snapshot).await?;
        }
        Ok(control)
    }

    /// Acquire one per-user stream slot. A zero limit means unlimited.
    pub fn try_acquire_stream(
        &self,
        user_id: i64,
        limit: usize,
    ) -> Result<StreamPermit, QuotaError> {
        let mut quotas = lock_quota(&self.quota);
        let entry = quotas.entry(user_id).or_default();
        if limit > 0 && entry.active_streams >= limit {
            return Err(QuotaError::StreamConcurrency { limit });
        }
        entry.active_streams = entry.active_streams.saturating_add(1);
        Ok(StreamPermit {
            quota: Arc::clone(&self.quota),
            user_id,
            released: false,
        })
    }

    /// Reserve one upload and its expected size. A zero limit means unlimited.
    /// The reservation counts against daily usage immediately; dropping without
    /// `commit` rolls those counters back, while `commit` keeps daily usage.
    pub fn try_reserve_upload(
        &self,
        user_id: i64,
        bytes: u64,
        concurrent_limit: usize,
        daily_count_limit: u64,
        daily_bytes_limit: u64,
    ) -> Result<UploadPermit, QuotaError> {
        let day = utc_day(now_sec());
        let mut quotas = lock_quota(&self.quota);
        let entry = quotas.entry(user_id).or_default();
        rotate_day(entry, day);
        if concurrent_limit > 0 && entry.active_uploads >= concurrent_limit {
            return Err(QuotaError::UploadConcurrency {
                limit: concurrent_limit,
            });
        }
        if daily_count_limit > 0 && entry.daily_upload_count.saturating_add(1) > daily_count_limit {
            return Err(QuotaError::DailyUploadCount {
                limit: daily_count_limit,
            });
        }
        if daily_bytes_limit > 0
            && entry.daily_upload_bytes.saturating_add(bytes) > daily_bytes_limit
        {
            return Err(QuotaError::DailyUploadBytes {
                limit: daily_bytes_limit,
            });
        }
        entry.active_uploads = entry.active_uploads.saturating_add(1);
        entry.daily_upload_count = entry.daily_upload_count.saturating_add(1);
        entry.daily_upload_bytes = entry.daily_upload_bytes.saturating_add(bytes);
        Ok(UploadPermit {
            quota: Arc::clone(&self.quota),
            user_id,
            day,
            bytes,
            committed: false,
        })
    }

    pub fn quota_snapshot(&self, user_id: i64) -> QuotaSnapshot {
        let day = utc_day(now_sec());
        let mut quotas = lock_quota(&self.quota);
        let entry = quotas.entry(user_id).or_default();
        rotate_day(entry, day);
        QuotaSnapshot {
            day: entry.day,
            active_streams: entry.active_streams,
            active_uploads: entry.active_uploads,
            daily_upload_count: entry.daily_upload_count,
            daily_upload_bytes: entry.daily_upload_bytes,
        }
    }

    pub fn try_acquire_stream_with_limits(
        &self,
        user_id: i64,
        per_user_stream_limit: usize,
    ) -> Result<StreamPermit, QuotaError> {
        self.try_acquire_stream(user_id, per_user_stream_limit)
    }

    pub fn try_reserve_upload_with_limits(
        &self,
        user_id: i64,
        bytes: u64,
        per_user_upload_limit: usize,
        daily_upload_count_limit: u64,
        daily_upload_bytes_limit: u64,
    ) -> Result<UploadPermit, QuotaError> {
        self.try_reserve_upload(
            user_id,
            bytes,
            per_user_upload_limit,
            daily_upload_count_limit,
            daily_upload_bytes_limit,
        )
    }

    pub fn try_acquire_stream_with_config(
        &self,
        user_id: i64,
        config: &Config,
    ) -> Result<StreamPermit, QuotaError> {
        self.try_acquire_stream(user_id, config.per_user_stream_limit)
    }

    pub fn try_reserve_upload_with_config(
        &self,
        user_id: i64,
        bytes: u64,
        config: &Config,
    ) -> Result<UploadPermit, QuotaError> {
        self.try_reserve_upload(
            user_id,
            bytes,
            config.per_user_upload_limit,
            config.daily_upload_count_limit,
            config.daily_upload_bytes_limit,
        )
    }

    /// 检查用户当前是否有权使用机器人（自动处理过期与白名单模式）。
    /// is_admin 为 true 时始终放行，管理员不受白名单限制。
    pub async fn is_allowed_with_admin(&self, user_id: i64, is_admin: bool) -> bool {
        if is_admin {
            return true;
        }
        let store = self.store.read().await;
        if !store.whitelist_mode {
            return true;
        }
        match store.users.get(&user_id) {
            Some(None) => true,
            Some(Some(expires_at)) => *expires_at > now_sec(),
            None => false,
        }
    }

    /// 检查用户当前是否有权使用机器人（自动处理过期与白名单模式）
    pub async fn is_allowed(&self, user_id: i64) -> bool {
        self.is_allowed_with_admin(user_id, false).await
    }

    /// 检查用户是否有明确的授权记录（不受白名单模式影响），用于身份区分
    pub async fn is_authorized(&self, user_id: i64) -> bool {
        let store = self.store.read().await;
        match store.users.get(&user_id) {
            Some(None) => true,
            Some(Some(expires_at)) => *expires_at > now_sec(),
            None => false,
        }
    }

    /// 返回用户的授权展示文本；未授权返回 None
    pub async fn grant_label(&self, user_id: i64) -> Option<String> {
        let store = self.store.read().await;
        match store.users.get(&user_id) {
            Some(None) => Some("永久授权".to_owned()),
            Some(Some(expires_at)) if *expires_at > now_sec() => {
                Some(format!("剩余 {}", human_duration(expires_at - now_sec())))
            }
            _ => None,
        }
    }

    /// 授权用户；seconds 为 None 表示永久
    pub async fn authorize(&self, user_id: i64, seconds: Option<i64>) -> Result<Grant> {
        let grant = match seconds {
            None => Grant::Permanent,
            Some(secs) => Grant::ExpiresAt(now_sec() + secs),
        };
        let stored = match grant {
            Grant::Permanent => None,
            Grant::ExpiresAt(ts) => Some(ts),
        };
        let _persist_guard = self.persist_lock.lock().await;
        {
            let mut store = self.store.write().await;
            store.users.insert(user_id, stored);
        }
        let snapshot = self.store.read().await.clone();
        self.persist(&snapshot).await?;
        Ok(grant)
    }

    /// 在现有授权基础上追加时长；永久授权保持不变，未授权用户按 now + seconds 起算。
    pub async fn extend(&self, user_id: i64, seconds: i64) -> Result<Grant> {
        let _persist_guard = self.persist_lock.lock().await;
        let grant = {
            let mut store = self.store.write().await;
            let existing = store.users.get(&user_id).copied();
            let grant = match existing {
                // 永久授权无需延长
                Some(None) => Grant::Permanent,
                // 限时授权：从当前到期时间或当前时刻向后顺延
                Some(Some(expires_at)) => {
                    let base = expires_at.max(now_sec());
                    Grant::ExpiresAt(base + seconds)
                }
                // 未授权：从现在开始计时
                None => Grant::ExpiresAt(now_sec() + seconds),
            };
            let stored = match grant {
                Grant::Permanent => None,
                Grant::ExpiresAt(ts) => Some(ts),
            };
            store.users.insert(user_id, stored);
            grant
        };
        let snapshot = self.store.read().await.clone();
        self.persist(&snapshot).await?;
        Ok(grant)
    }

    /// 记录用户的展示信息（用户名与姓名），用于授权列表展示。
    pub async fn remember_profile(
        &self,
        user_id: i64,
        username: Option<&str>,
        first_name: Option<&str>,
    ) -> Result<()> {
        let profile = UserProfile {
            username: username.map(str::to_owned),
            first_name: first_name.map(str::to_owned),
        };
        if profile.username.is_none() && profile.first_name.is_none() {
            return Ok(());
        }
        let _persist_guard = self.persist_lock.lock().await;
        let changed = {
            let mut store = self.store.write().await;
            if store.profiles.get(&user_id) == Some(&profile) {
                false
            } else {
                store.profiles.insert(user_id, profile);
                true
            }
        };
        if changed {
            let snapshot = self.store.read().await.clone();
            self.persist(&snapshot).await?;
        }
        Ok(())
    }

    /// 返回用户展示标签；有资料时附带用户名与姓名。
    pub async fn display_label(&self, user_id: i64) -> String {
        let store = self.store.read().await;
        match store.profiles.get(&user_id) {
            Some(profile) => profile.label(user_id),
            None => user_id.to_string(),
        }
    }

    pub async fn revoke(&self, user_id: i64) -> Result<bool> {
        let _persist_guard = self.persist_lock.lock().await;
        let removed = self.store.write().await.users.remove(&user_id).is_some();
        if removed {
            let snapshot = self.store.read().await.clone();
            self.persist(&snapshot).await?;
        }
        Ok(removed)
    }

    pub async fn toggle_whitelist(&self) -> Result<bool> {
        let _persist_guard = self.persist_lock.lock().await;
        let enabled = {
            let mut store = self.store.write().await;
            store.whitelist_mode = !store.whitelist_mode;
            store.whitelist_mode
        };
        let snapshot = self.store.read().await.clone();
        self.persist(&snapshot).await?;
        Ok(enabled)
    }

    pub async fn whitelist_mode(&self) -> bool {
        self.store.read().await.whitelist_mode
    }

    /// 返回当前有效的授权列表（已过期的不返回），按用户 ID 排序
    pub async fn list(&self) -> Vec<(i64, Grant)> {
        let store = self.store.read().await;
        let mut grants: Vec<(i64, Grant)> = store
            .users
            .iter()
            .map(|(id, expires)| {
                (
                    *id,
                    match expires {
                        None => Grant::Permanent,
                        Some(ts) => Grant::ExpiresAt(*ts),
                    },
                )
            })
            .filter(|(_, grant)| grant.active())
            .collect();
        grants.sort_by_key(|(id, _)| *id);
        grants
    }

    pub async fn count(&self) -> usize {
        self.list().await.len()
    }

    async fn persist(&self, store: &AuthStore) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(store)?;
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("写入授权数据失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("替换授权数据失败：{}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Grant, human_duration, now_sec};

    #[test]
    fn grant_active_and_labels() {
        assert!(Grant::Permanent.active());
        assert_eq!(Grant::Permanent.label(), "永久");
        let future = Grant::ExpiresAt(now_sec() + 7200);
        assert!(future.active());
        assert_eq!(future.label(), "剩余 2 小时");
        let past = Grant::ExpiresAt(now_sec() - 10);
        assert!(!past.active());
    }

    #[test]
    fn formats_duration_units() {
        assert_eq!(human_duration(90), "1 分钟");
        assert_eq!(human_duration(3600), "1 小时");
        assert_eq!(human_duration(172800), "2 天");
        assert_eq!(human_duration(0), "已过期");
    }

    #[tokio::test]
    async fn extend_accumulates_and_keeps_permanent() {
        let dir = std::env::temp_dir().join(format!("fsb-extend-test-{}", now_sec()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        let empty = std::collections::HashSet::new();
        let control = super::AuthControl::open(path, &empty, &empty)
            .await
            .unwrap();
        // 首次追加即从现在开始计时
        let first = control.extend(7001, 3600).await.unwrap();
        assert!(matches!(first, Grant::ExpiresAt(_)));
        // 再次追加应在原到期时间上累加
        let second = control.extend(7001, 3600).await.unwrap();
        match (first, second) {
            (Grant::ExpiresAt(a), Grant::ExpiresAt(b)) => assert_eq!(b - a, 3600),
            _ => panic!("应为限时授权"),
        }
        // 永久授权追加后仍为永久
        control.authorize(7002, None).await.unwrap();
        assert_eq!(control.extend(7002, 3600).await.unwrap(), Grant::Permanent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_drive_signing_ttl_user_binding_and_legacy_behavior() {
        let settings = crate::admin::AdminSettings {
            signing_ttl_sec: 300,
            signing_bind_user: true,
            allow_legacy_links: false,
            ..crate::admin::AdminSettings::default()
        };
        let signer = super::LinkSigner::from_settings(Some("test-secret"), &settings).unwrap();
        let issued = signer.issue_at("file-token", Some(77), 1_000).unwrap();
        assert_eq!(issued.expires_at, 1_300);
        assert!(signer.binds_user());
        assert_eq!(
            signer.verify_at("file-token", None, None, None, 1_001),
            Err(super::LinkError::MissingExpiry)
        );
        assert!(super::LinkSigner::from_settings(Some(""), &settings).is_none());
    }

    #[test]
    fn signed_links_verify_expiry_and_optional_user_binding() {
        let signer = super::LinkSigner::new("test-secret", 60, true, false).unwrap();
        let issued = signer.issue_at("abc123", Some(42), 1_000).unwrap();
        assert_eq!(issued.signature.len(), 64);
        assert_eq!(
            signer
                .verify_at(
                    "abc123",
                    Some(&issued.expires_at.to_string()),
                    Some(&issued.signature),
                    Some(42),
                    1_010,
                )
                .unwrap(),
            super::LinkVerification::Valid
        );
        assert_eq!(
            signer.verify_at(
                "abc123",
                Some(&issued.expires_at.to_string()),
                Some(&issued.signature),
                Some(43),
                1_010,
            ),
            Err(super::LinkError::InvalidSignature)
        );
        assert_eq!(
            signer.verify_at(
                "abc123",
                Some(&issued.expires_at.to_string()),
                Some(&issued.signature),
                Some(42),
                1_061,
            ),
            Err(super::LinkError::Expired)
        );
    }

    #[test]
    fn signed_links_keep_explicit_legacy_compatibility() {
        let legacy = super::LinkSigner::new("test-secret", 60, false, true).unwrap();
        assert_eq!(
            legacy.verify_at("abc", None, None, None, 1_000).unwrap(),
            super::LinkVerification::Legacy
        );
        let strict = super::LinkSigner::new("test-secret", 60, false, false).unwrap();
        assert_eq!(
            strict.verify_at("abc", None, None, None, 1_000),
            Err(super::LinkError::MissingExpiry)
        );
    }

    #[tokio::test]
    async fn quota_limits_and_permit_drop_are_enforced() {
        let path = std::env::temp_dir().join(format!("fsb-quota-test-{}", now_sec()));
        let empty = std::collections::HashSet::new();
        let control = super::AuthControl::open(path.clone(), &empty, &empty)
            .await
            .unwrap();
        let stream = control.try_acquire_stream(7, 1).unwrap();
        assert!(matches!(
            control.try_acquire_stream(7, 1),
            Err(super::QuotaError::StreamConcurrency { limit: 1 })
        ));
        drop(stream);
        let _stream_again = control.try_acquire_stream(7, 1).unwrap();
        let upload = control.try_reserve_upload(7, 10, 1, 1, 10).unwrap();
        assert!(matches!(
            control.try_reserve_upload(7, 1, 1, 1, 10),
            Err(super::QuotaError::UploadConcurrency { limit: 1 })
        ));
        drop(upload);
        let upload = control.try_reserve_upload(7, 10, 1, 1, 10).unwrap();
        upload.commit();
        assert_eq!(control.quota_snapshot(7).daily_upload_count, 1);
        assert_eq!(control.quota_snapshot(7).daily_upload_bytes, 10);
        assert!(matches!(
            control.try_reserve_upload(7, 1, 1, 1, 10),
            Err(super::QuotaError::DailyUploadCount { limit: 1 })
        ));
        drop(control);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn admin_bypasses_whitelist_and_defaults_to_permanent() {
        let dir = std::env::temp_dir().join(format!("fsb-auth-test-{}", now_sec()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        let allowed: std::collections::HashSet<i64> = [2002].into_iter().collect();
        let admins: std::collections::HashSet<i64> = [1001].into_iter().collect();
        let control = super::AuthControl::open(path.clone(), &allowed, &admins)
            .await
            .unwrap();
        // 管理员与白名单用户默认永久授权
        assert_eq!(control.grant_label(1001).await.as_deref(), Some("永久授权"));
        assert_eq!(control.grant_label(2002).await.as_deref(), Some("永久授权"));
        // 白名单模式开启后管理员依然放行
        assert!(control.whitelist_mode().await);
        assert!(control.is_allowed_with_admin(1001, true).await);
        assert!(control.is_allowed_with_admin(2002, false).await);
        // 未授权普通用户被拒绝
        assert!(!control.is_allowed_with_admin(3003, false).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
