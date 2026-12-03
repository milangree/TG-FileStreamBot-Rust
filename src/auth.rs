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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthStore {
    /// user_id -> 到期 Unix 秒；None 表示永久授权
    pub users: HashMap<i64, Option<i64>>,
    /// true = 仅授权用户可用；false = 所有用户可用
    pub whitelist_mode: bool,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self {
            users: HashMap::new(),
            whitelist_mode: false,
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
        let mut store = self.store.write().await;
        let grant = match seconds {
            None => Grant::Permanent,
            Some(secs) => Grant::ExpiresAt(now_sec() + secs),
        };
        let stored = match grant {
            Grant::Permanent => None,
            Grant::ExpiresAt(ts) => Some(ts),
        };
        store.users.insert(user_id, stored);
        self.persist(&store).await?;
        Ok(grant)
    }

    pub async fn revoke(&self, user_id: i64) -> Result<bool> {
        let mut store = self.store.write().await;
        let removed = store.users.remove(&user_id).is_some();
        if removed {
            self.persist(&store).await?;
        }
        Ok(removed)
    }

    pub async fn toggle_whitelist(&self) -> Result<bool> {
        let mut store = self.store.write().await;
        store.whitelist_mode = !store.whitelist_mode;
        let enabled = store.whitelist_mode;
        self.persist(&store).await?;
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
