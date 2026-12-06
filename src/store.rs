use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs,
    sync::{Mutex, RwLock},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileEntry {
    pub token: String,
    pub channel_message_id: i32,
    pub file_name: String,
    pub file_size: u64,
    pub mime_type: String,
    pub file_unique_id: String,
    pub owner_id: i64,
    /// 发送者私聊的 chat id；流式读取优先从这里取回原始消息，
    /// 因为机器人 MTProto 会话通常拿不到频道的 access_hash。
    #[serde(default)]
    pub source_chat_id: i64,
    /// 原始文件消息在发送者私聊中的消息 id。
    #[serde(default)]
    pub source_message_id: i32,
    /// Bot API 文件标识；有值时优先用 Bot API 下载，避开 MTProto 频道 access_hash 问题。
    #[serde(default)]
    pub file_id: String,
    /// Unix 时间戳（秒）；缺失或为 null 表示永久保留。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Unix 时间戳（秒）；设置后所有媒体链接返回 410。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    /// 低基数的文件级访问摘要；旧索引缺失时使用空摘要。
    #[serde(default)]
    pub access: AccessSummary,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessSummary {
    pub last_access_at: Option<i64>,
    pub last_status: Option<u16>,
    pub requests: u64,
    pub bytes_served: u64,
    pub status_counts: BTreeMap<u16, u64>,
}

impl AccessSummary {
    fn record(&mut self, status: u16, bytes: u64, now: i64) {
        self.last_access_at = Some(now);
        self.last_status = Some(status);
        self.requests = self.requests.saturating_add(1);
        self.bytes_served = self.bytes_served.saturating_add(bytes);
        let count = self.status_counts.entry(status).or_default();
        *count = count.saturating_add(1);
    }
}

struct TokenReservationState {
    id: u64,
    expires_at: Instant,
}

#[derive(Default)]
struct IndexData {
    entries: HashMap<String, FileEntry>,
    // Reverse lookup keeps duplicate checks proportional to one file's entries,
    // rather than scanning the complete index on every upload.
    by_unique_id: HashMap<String, HashSet<String>>,
    // Reservations are intentionally in-memory: an unfinished copyMessage must
    // not make a token durable, and its TTL bounds a crashed upload's impact.
    reservations: HashMap<String, TokenReservationState>,
    next_reservation_id: u64,
}

#[derive(Clone)]
pub struct FileIndex {
    path: PathBuf,
    data: Arc<RwLock<IndexData>>,
    // Serialize snapshots so a slower fs write cannot overwrite a newer one.
    persist: Arc<Mutex<()>>,
    // Access counters are updated in memory on the request path and flushed periodically.
    access_revision: Arc<AtomicU64>,
    persisted_access_revision: Arc<AtomicU64>,
}

impl FileIndex {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建索引目录失败：{}", parent.display()))?;
        }
        let entries: HashMap<String, FileEntry> = match fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("解析索引文件失败：{}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("读取索引文件失败：{}", path.display()));
            }
        };
        let mut by_unique_id: HashMap<String, HashSet<String>> = HashMap::new();
        for (token, entry) in &entries {
            by_unique_id
                .entry(entry.file_unique_id.clone())
                .or_default()
                .insert(token.clone());
        }
        Ok(Self {
            path,
            data: Arc::new(RwLock::new(IndexData {
                entries,
                by_unique_id,
                reservations: HashMap::new(),
                next_reservation_id: 0,
            })),
            persist: Arc::new(Mutex::new(())),
            access_revision: Arc::new(AtomicU64::new(0)),
            persisted_access_revision: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Return an active, non-expired and non-revoked entry for user-facing lookups.
    pub async fn get(&self, token: &str) -> Option<FileEntry> {
        let data = self.data.read().await;
        data.entries
            .get(token)
            .filter(|entry| !is_expired(entry.expires_at, unix_now()) && entry.revoked_at.is_none())
            .cloned()
    }

    /// Return an entry including expired or revoked state for administration and auditing.
    pub async fn lookup(&self, token: &str) -> Option<FileEntry> {
        let data = self.data.read().await;
        data.entries.get(token).cloned()
    }

    /// Mark a link revoked or restore it, preserving all other entry metadata.
    pub async fn set_revoked(
        &self,
        token: &str,
        revoked: bool,
        now: i64,
    ) -> Result<Option<FileEntry>> {
        let _persist = self.persist.lock().await;
        let previous_revoked_at;
        let updated;
        {
            let mut data = self.data.write().await;
            let Some(entry) = data.entries.get_mut(token) else {
                return Ok(None);
            };
            previous_revoked_at = entry.revoked_at;
            let next_revoked_at = if revoked {
                entry.revoked_at.or(Some(now))
            } else {
                None
            };
            if entry.revoked_at == next_revoked_at {
                return Ok(Some(entry.clone()));
            }
            entry.revoked_at = next_revoked_at;
            updated = entry.clone();
        }
        let bytes = {
            let data = self.data.read().await;
            serde_json::to_vec_pretty(&data.entries)?
        };
        if let Err(error) = self.write_bytes(bytes).await {
            let mut data = self.data.write().await;
            if let Some(entry) = data.entries.get_mut(token) {
                entry.revoked_at = previous_revoked_at;
            }
            return Err(error);
        }
        Ok(Some(updated))
    }

    /// Record a response summary in memory. A periodic task persists these counters.
    pub async fn record_access(&self, token: &str, status: u16, bytes: u64, now: i64) -> bool {
        let mut data = self.data.write().await;
        let Some(entry) = data.entries.get_mut(token) else {
            return false;
        };
        entry.access.record(status, bytes, now);
        self.access_revision.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Persist access summaries without blocking the HTTP response path.
    pub async fn flush_access(&self) -> Result<bool> {
        let _persist = self.persist.lock().await;
        let (entries, revision) = {
            let data = self.data.read().await;
            (
                data.entries.clone(),
                self.access_revision.load(Ordering::Acquire),
            )
        };
        if revision == self.persisted_access_revision.load(Ordering::Acquire) {
            return Ok(false);
        }
        let bytes = serde_json::to_vec_pretty(&entries)?;
        self.write_bytes(bytes).await?;
        if self.access_revision.load(Ordering::Acquire) == revision {
            self.persisted_access_revision
                .store(revision, Ordering::Release);
        }
        Ok(true)
    }

    /// Reserve a token while an external archive operation is in flight.
    /// The reservation is checked and installed under one write lock, so two
    /// concurrent uploads can never receive the same token. Reservations are
    /// in-memory and expire automatically when this method or cleanup runs.
    pub async fn reserve_token(
        &self,
        base: &str,
        preferred_len: usize,
        ttl: Duration,
    ) -> Result<TokenReservation> {
        if ttl.is_zero() {
            bail!("token 预留 TTL 必须大于 0");
        }
        let mut data = self.data.write().await;
        let now = Instant::now();
        data.reservations
            .retain(|_, reservation| reservation.expires_at > now);
        let token = next_available_token(&data, base, preferred_len)?;
        data.next_reservation_id = data.next_reservation_id.wrapping_add(1);
        let id = data.next_reservation_id;
        data.reservations.insert(
            token.clone(),
            TokenReservationState {
                id,
                expires_at: now + ttl,
            },
        );
        Ok(TokenReservation {
            index: self.clone(),
            token,
            id,
            committed: false,
        })
    }

    /// Remove expired persisted entries. Entries without an explicit expiry
    /// remain untouched, preserving old JSON indexes exactly.
    pub async fn cleanup_expired_entries(&self, now: i64) -> Result<usize> {
        let _persist = self.persist.lock().await;
        let (entries, removed) = {
            let mut data = self.data.write().await;
            let expired: Vec<String> = data
                .entries
                .iter()
                .filter(|(_, entry)| is_expired(entry.expires_at, now))
                .map(|(token, _)| token.clone())
                .collect();
            if expired.is_empty() {
                return Ok(0);
            }
            for token in &expired {
                if let Some(entry) = data.entries.remove(token) {
                    remove_reverse_index(&mut data.by_unique_id, &entry);
                }
            }
            (data.entries.clone(), expired.len())
        };
        let bytes = serde_json::to_vec_pretty(&entries)?;
        if let Err(error) = self.write_bytes(bytes).await {
            // Re-open the current on-disk snapshot to avoid silently keeping a
            // partially persisted in-memory index after a failed cleanup.
            let mut data = self.data.write().await;
            let restored: HashMap<String, FileEntry> = match fs::read(&self.path).await {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(entries),
                Err(_) => entries,
            };
            data.entries = restored;
            data.by_unique_id = build_reverse_index(&data.entries);
            return Err(error);
        }
        Ok(removed)
    }

    /// Remove reservations whose TTL elapsed. This is cheap and safe to call
    /// from a periodic task; callers do not need to track individual uploads.
    pub async fn cleanup_expired_reservations(&self) -> usize {
        let mut data = self.data.write().await;
        let before = data.reservations.len();
        data.reservations
            .retain(|_, reservation| reservation.expires_at > Instant::now());
        before.saturating_sub(data.reservations.len())
    }

    pub async fn insert(&self, entry: FileEntry) -> Result<()> {
        let _persist = self.persist.lock().await;
        {
            let mut data = self.data.write().await;
            data.reservations
                .retain(|_, reservation| reservation.expires_at > Instant::now());
            if data.reservations.contains_key(&entry.token) {
                bail!("token {} 已被预留", entry.token);
            }
            if let Some(previous) = data.entries.insert(entry.token.clone(), entry.clone()) {
                if let Some(tokens) = data.by_unique_id.get_mut(&previous.file_unique_id) {
                    tokens.remove(&previous.token);
                    if tokens.is_empty() {
                        data.by_unique_id.remove(&previous.file_unique_id);
                    }
                }
            }
            data.by_unique_id
                .entry(entry.file_unique_id.clone())
                .or_default()
                .insert(entry.token.clone());
        }
        // Serialize under a read lock so lookups stay concurrent without cloning the whole index.
        let bytes = {
            let data = self.data.read().await;
            serde_json::to_vec_pretty(&data.entries)?
        };
        self.write_bytes(bytes).await
    }

    /// 查找同一文件的已有条目；按 Telegram 文件唯一 ID 判定重复。
    /// 优先返回最早的一批（短 token 优先），确保重复上传始终返回第一次生成的链接。
    pub async fn find_duplicate(&self, file_unique_id: &str) -> Option<FileEntry> {
        let now = unix_now();
        let data = self.data.read().await;
        data.by_unique_id
            .get(file_unique_id)
            .into_iter()
            .flatten()
            .filter_map(|token| data.entries.get(token))
            .filter(|entry| !is_expired(entry.expires_at, now) && entry.revoked_at.is_none())
            .min_by(|a, b| token_rank(&a.token).cmp(&token_rank(&b.token)))
            .cloned()
    }

    /// List expired entries so callers can clean their external archive copies.
    pub async fn expired_entries(&self, now: i64) -> Vec<FileEntry> {
        let data = self.data.read().await;
        data.entries
            .values()
            .filter(|entry| is_expired(entry.expires_at, now))
            .cloned()
            .collect()
    }

    /// 列出同一文件（按 Telegram 文件唯一 ID）的全部有效条目，按首次生成顺序排列。
    pub async fn list_by_file_unique_id(&self, file_unique_id: &str) -> Vec<FileEntry> {
        let data = self.data.read().await;
        let mut matched: Vec<FileEntry> = data
            .by_unique_id
            .get(file_unique_id)
            .into_iter()
            .flatten()
            .filter_map(|token| data.entries.get(token))
            .filter(|entry| !is_expired(entry.expires_at, unix_now()) && entry.revoked_at.is_none())
            .cloned()
            .collect();
        matched.sort_by(|a, b| token_rank(&a.token).cmp(&token_rank(&b.token)));
        matched
    }

    /// 按 token 删除条目，返回是否删除成功。
    pub async fn remove(&self, token: &str) -> Result<bool> {
        let _persist = self.persist.lock().await;
        let entries = {
            let mut data = self.data.write().await;
            let Some(entry) = data.entries.remove(token) else {
                return Ok(false);
            };
            if let Some(tokens) = data.by_unique_id.get_mut(&entry.file_unique_id) {
                tokens.remove(token);
                if tokens.is_empty() {
                    data.by_unique_id.remove(&entry.file_unique_id);
                }
            }
            data.entries.clone()
        };
        let bytes = serde_json::to_vec_pretty(&entries)?;
        self.write_bytes(bytes).await?;
        Ok(true)
    }

    /// Legacy read-only helper. New writes must use `reserve_token` so the
    /// check-and-claim operation is atomic across concurrent uploads.
    pub async fn unique_token(&self, base: &str, preferred_len: usize) -> String {
        let data = self.data.read().await;
        next_available_token(&data, base, preferred_len).unwrap_or_else(|_| base.to_owned())
    }

    async fn release_reservation(&self, token: &str, id: u64) {
        let mut data = self.data.write().await;
        if data
            .reservations
            .get(token)
            .is_some_and(|reservation| reservation.id == id)
        {
            data.reservations.remove(token);
        }
    }

    async fn commit_reservation(
        &self,
        reservation: &mut TokenReservation,
        entry: FileEntry,
    ) -> Result<()> {
        if reservation.committed || entry.token != reservation.token {
            bail!("token reservation 无效或已提交");
        }
        let _persist = self.persist.lock().await;
        let previous = {
            let mut data = self.data.write().await;
            let Some(state) = data.reservations.get(&reservation.token) else {
                bail!("token reservation 已释放或已过期");
            };
            if state.id != reservation.id || state.expires_at <= Instant::now() {
                data.reservations.remove(&reservation.token);
                bail!("token reservation 已释放或已过期");
            }
            if data.entries.contains_key(&entry.token) {
                bail!("token {} 已存在", entry.token);
            }
            data.reservations.remove(&reservation.token);
            data.by_unique_id
                .entry(entry.file_unique_id.clone())
                .or_default()
                .insert(entry.token.clone());
            data.entries.insert(entry.token.clone(), entry)
        };
        let bytes = {
            let data = self.data.read().await;
            serde_json::to_vec_pretty(&data.entries)?
        };
        if let Err(error) = self.write_bytes(bytes).await {
            let mut data = self.data.write().await;
            if let Some(inserted) = data.entries.remove(&reservation.token) {
                remove_reverse_index(&mut data.by_unique_id, &inserted);
            }
            if let Some(previous) = previous {
                data.by_unique_id
                    .entry(previous.file_unique_id.clone())
                    .or_default()
                    .insert(previous.token.clone());
                data.entries.insert(previous.token.clone(), previous);
            }
            return Err(error);
        }
        reservation.committed = true;
        Ok(())
    }

    async fn write_bytes(&self, bytes: Vec<u8>) -> Result<()> {
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("写入索引文件失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("替换索引文件失败：{}", self.path.display()))?;
        Ok(())
    }
}

/// A token claimed by `FileIndex::reserve_token` until committed or released.
pub struct TokenReservation {
    index: FileIndex,
    token: String,
    id: u64,
    committed: bool,
}

impl TokenReservation {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Persist the finished entry and atomically consume this reservation.
    pub async fn commit(mut self, entry: FileEntry) -> Result<()> {
        let index = self.index.clone();
        index.commit_reservation(&mut self, entry).await
    }

    /// Release a failed/incomplete reservation immediately. TTL cleanup still
    /// handles callers that drop a reservation without calling this method.
    pub async fn release(self) {
        self.index.release_reservation(&self.token, self.id).await;
    }
}

impl Drop for TokenReservation {
    fn drop(&mut self) {
        // Drop cannot await. The reservation's timer, started by reserve_token,
        // performs eventual cleanup; explicit `release` is available for fast
        // failure paths.
    }
}

fn next_available_token(data: &IndexData, base: &str, preferred_len: usize) -> Result<String> {
    let preferred_len = preferred_len.max(5);
    let token_base = expand_token_base(base, preferred_len)?;
    let start = preferred_len.min(token_base.len());
    for length in start..=token_base.len() {
        let candidate = token_base[..length].to_owned();
        if !data.entries.contains_key(&candidate) && !data.reservations.contains_key(&candidate) {
            return Ok(candidate);
        }
    }
    let mut suffix = data.entries.len().saturating_add(data.reservations.len());
    loop {
        let candidate = format!("{token_base}-{suffix}");
        if !data.entries.contains_key(&candidate) && !data.reservations.contains_key(&candidate) {
            return Ok(candidate);
        }
        suffix = suffix.saturating_add(1);
    }
}

fn expand_token_base(base: &str, target_len: usize) -> Result<String> {
    if base.len() >= target_len {
        return Ok(base.to_owned());
    }
    let mut expanded = String::new();
    expanded
        .try_reserve(target_len.saturating_sub(base.len()))
        .map_err(|error| anyhow::anyhow!("链接令牌长度过大，无法分配内存：{error}"))?;
    expanded.push_str(base);
    let mut counter = 0u64;
    while expanded.len() < target_len {
        let seed = format!("{base}:{counter}");
        expanded.push_str(&format!("{:x}", md5::compute(seed.as_bytes())));
        counter = counter.wrapping_add(1);
    }
    expanded.truncate(target_len);
    Ok(expanded)
}

fn remove_reverse_index(by_unique_id: &mut HashMap<String, HashSet<String>>, entry: &FileEntry) {
    if let Some(tokens) = by_unique_id.get_mut(&entry.file_unique_id) {
        tokens.remove(&entry.token);
        if tokens.is_empty() {
            by_unique_id.remove(&entry.file_unique_id);
        }
    }
}

fn build_reverse_index(entries: &HashMap<String, FileEntry>) -> HashMap<String, HashSet<String>> {
    let mut by_unique_id = HashMap::new();
    for (token, entry) in entries {
        by_unique_id
            .entry(entry.file_unique_id.clone())
            .or_insert_with(HashSet::new)
            .insert(token.clone());
    }
    by_unique_id
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn is_expired(expires_at: Option<i64>, now: i64) -> bool {
    expires_at.is_some_and(|expires_at| expires_at <= now)
}

/// 计算 token 的先后顺序：无后缀最早，随后按数字后缀升序。
fn token_rank(token: &str) -> (u8, u64) {
    match token.rsplit_once('-') {
        Some((_, suffix)) => match suffix.parse::<u64>() {
            Ok(n) => (1, n),
            // 非数字后缀排在所有数字后缀之后
            Err(_) => (2, 0),
        },
        None => (0, 0),
    }
}

pub fn make_hash(name: &str, size: u64, mime: &str, file_unique_id: &str) -> String {
    let input = format!("{name}{size}{mime}{file_unique_id}");
    format!("{:x}", md5::compute(input.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::{FileEntry, FileIndex, token_rank};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn ranks_tokens_by_suffix_number() {
        // 无后缀最早
        assert!(token_rank("abc") < token_rank("abc-1"));
        // 序号按数值而非字符长度比较
        assert!(token_rank("abc-4") < token_rank("abc-10"));
        assert!(token_rank("abc-1") < token_rank("abc-4"));
        // 非数字后缀排最后
        assert!(token_rank("abc-10") < token_rank("abc-x"));
    }

    fn temp_path() -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("tgfsb-store-{}-{nonce}.json", std::process::id()))
    }

    fn entry(token: &str, unique_id: &str) -> FileEntry {
        FileEntry {
            token: token.to_owned(),
            channel_message_id: 1,
            file_name: "file.bin".to_owned(),
            file_size: 3,
            mime_type: "application/octet-stream".to_owned(),
            file_unique_id: unique_id.to_owned(),
            owner_id: 1,
            source_chat_id: 1,
            source_message_id: 1,
            file_id: "file-id".to_owned(),
            expires_at: None,
            revoked_at: None,
            access: super::AccessSummary::default(),
        }
    }

    #[tokio::test]
    async fn concurrent_reservations_claim_distinct_tokens_and_release_for_reuse() {
        let path = temp_path();
        let index = FileIndex::open(&path).await.unwrap();
        let (first, second) = tokio::join!(
            index.reserve_token("abcdef", 3, Duration::from_secs(30)),
            index.reserve_token("abcdef", 3, Duration::from_secs(30)),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_ne!(first.token(), second.token());
        let released = first.token().to_owned();
        first.release().await;
        let replacement = index
            .reserve_token("abcdef", 3, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(replacement.token(), released);
        replacement.release().await;
        second.release().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn reservations_support_minimum_and_arbitrary_lengths() {
        let path = temp_path();
        let index = FileIndex::open(&path).await.unwrap();

        let minimum = index
            .reserve_token("abcdef", 1, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(minimum.token().len(), 5);
        minimum.release().await;

        let long = index
            .reserve_token("abcdef", 64, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(long.token().len(), 64);
        long.release().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn expiry_hides_then_removes_entries_and_preserves_legacy_entries() {
        let path = temp_path();
        let index = FileIndex::open(&path).await.unwrap();
        let now = super::unix_now();
        let mut expired = entry("expired", "same");
        expired.expires_at = Some(now - 1);
        index.insert(expired).await.unwrap();
        index.insert(entry("permanent", "same")).await.unwrap();

        assert!(index.get("expired").await.is_none());
        assert_eq!(
            index.find_duplicate("same").await.unwrap().token,
            "permanent"
        );
        assert_eq!(index.expired_entries(now).await.len(), 1);
        assert_eq!(index.cleanup_expired_entries(now).await.unwrap(), 1);
        assert!(index.get("expired").await.is_none());
        assert_eq!(
            index.find_duplicate("same").await.unwrap().token,
            "permanent"
        );

        // Existing JSON entries without expires_at remain permanent.
        let reopened = FileIndex::open(&path).await.unwrap();
        assert_eq!(reopened.get("permanent").await.unwrap().expires_at, None);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn revoke_restore_and_access_summary_survive_reopen() {
        let path = temp_path();
        let index = FileIndex::open(&path).await.unwrap();
        index
            .insert(entry("audit-token", "audit-file"))
            .await
            .unwrap();

        let now = super::unix_now();
        assert!(
            index
                .set_revoked("audit-token", true, now)
                .await
                .unwrap()
                .is_some()
        );
        assert!(index.get("audit-token").await.is_none());
        assert!(
            index
                .lookup("audit-token")
                .await
                .unwrap()
                .revoked_at
                .is_some()
        );

        assert!(index.record_access("audit-token", 410, 0, now).await);
        assert!(index.record_access("audit-token", 206, 128, now + 1).await);
        assert!(index.flush_access().await.unwrap());
        let summary = index.lookup("audit-token").await.unwrap().access;
        assert_eq!(summary.requests, 2);
        assert_eq!(summary.bytes_served, 128);
        assert_eq!(summary.last_status, Some(206));
        assert_eq!(summary.status_counts.get(&410), Some(&1));
        assert_eq!(summary.status_counts.get(&206), Some(&1));

        let restored = index
            .set_revoked("audit-token", false, now + 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.revoked_at, None);
        assert!(index.get("audit-token").await.is_some());
        let reopened = FileIndex::open(&path).await.unwrap();
        let restored = reopened.lookup("audit-token").await.unwrap();
        assert_eq!(restored.access.requests, 2);
        assert_eq!(restored.revoked_at, None);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn reverse_index_and_snapshot_order_survive_reopen() {
        let path = temp_path();
        let index = FileIndex::open(&path).await.unwrap();
        index.insert(entry("abc-1", "same")).await.unwrap();
        index.insert(entry("abc", "same")).await.unwrap();
        index.insert(entry("other", "different")).await.unwrap();

        assert_eq!(index.find_duplicate("same").await.unwrap().token, "abc");
        assert_eq!(index.list_by_file_unique_id("same").await.len(), 2);
        assert!(index.remove("abc-1").await.unwrap());
        assert_eq!(index.find_duplicate("same").await.unwrap().token, "abc");

        // The on-disk snapshot must include the latest removal and reverse-index rebuild.
        let reopened = FileIndex::open(&path).await.unwrap();
        assert!(reopened.get("abc-1").await.is_none());
        assert_eq!(reopened.find_duplicate("same").await.unwrap().token, "abc");
        assert_eq!(
            reopened.find_duplicate("different").await.unwrap().token,
            "other"
        );
        let _ = std::fs::remove_file(path);
    }
}
