use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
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
}

#[derive(Default)]
struct IndexData {
    entries: HashMap<String, FileEntry>,
    // Reverse lookup keeps duplicate checks proportional to one file's entries,
    // rather than scanning the complete index on every upload.
    by_unique_id: HashMap<String, HashSet<String>>,
}

#[derive(Clone)]
pub struct FileIndex {
    path: PathBuf,
    data: Arc<RwLock<IndexData>>,
    // Serialize snapshots so a slower fs write cannot overwrite a newer one.
    persist: Arc<Mutex<()>>,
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
            })),
            persist: Arc::new(Mutex::new(())),
        })
    }

    pub async fn get(&self, token: &str) -> Option<FileEntry> {
        self.data.read().await.entries.get(token).cloned()
    }

    pub async fn insert(&self, entry: FileEntry) -> Result<()> {
        let _persist = self.persist.lock().await;
        {
            let mut data = self.data.write().await;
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
        let data = self.data.read().await;
        data.by_unique_id
            .get(file_unique_id)
            .into_iter()
            .flatten()
            .filter_map(|token| data.entries.get(token))
            .min_by(|a, b| token_rank(&a.token).cmp(&token_rank(&b.token)))
            .cloned()
    }

    /// 列出同一文件（按 Telegram 文件唯一 ID）的全部条目，按首次生成顺序排列。
    pub async fn list_by_file_unique_id(&self, file_unique_id: &str) -> Vec<FileEntry> {
        let data = self.data.read().await;
        let mut matched: Vec<FileEntry> = data
            .by_unique_id
            .get(file_unique_id)
            .into_iter()
            .flatten()
            .filter_map(|token| data.entries.get(token))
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

    pub async fn unique_token(&self, base: &str, preferred_len: usize) -> String {
        let data = self.data.read().await;
        for length in preferred_len..=base.len() {
            let candidate = base[..length].to_owned();
            if !data.entries.contains_key(&candidate) {
                return candidate;
            }
        }
        let mut suffix = data.entries.len();
        loop {
            let candidate = format!("{base}-{suffix}");
            if !data.entries.contains_key(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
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
    use std::time::{SystemTime, UNIX_EPOCH};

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
        }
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
