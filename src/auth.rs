use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{fs, sync::RwLock};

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
        };
        if changed {
            let snapshot = control.store.read().await.clone();
            control.persist(&snapshot).await?;
        }
        Ok(control)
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
