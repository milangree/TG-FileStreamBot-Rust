use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{fs, sync::RwLock};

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
}

#[derive(Clone)]
pub struct FileIndex {
    path: PathBuf,
    entries: Arc<RwLock<HashMap<String, FileEntry>>>,
}

impl FileIndex {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建索引目录失败：{}", parent.display()))?;
        }
        let entries = match fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("解析索引文件失败：{}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("读取索引文件失败：{}", path.display()));
            }
        };
        Ok(Self {
            path,
            entries: Arc::new(RwLock::new(entries)),
        })
    }

    pub async fn get(&self, token: &str) -> Option<FileEntry> {
        self.entries.read().await.get(token).cloned()
    }

    pub async fn insert(&self, entry: FileEntry) -> Result<()> {
        let mut entries = self.entries.write().await;
        entries.insert(entry.token.clone(), entry);
        let bytes = serde_json::to_vec_pretty(&*entries)?;
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("写入索引文件失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("替换索引文件失败：{}", self.path.display()))?;
        Ok(())
    }

    pub async fn unique_token(&self, base: &str, preferred_len: usize) -> String {
        let entries = self.entries.read().await;
        for length in preferred_len..=base.len() {
            let candidate = base[..length].to_owned();
            if !entries.contains_key(&candidate) {
                return candidate;
            }
        }
        let mut suffix = entries.len();
        loop {
            let candidate = format!("{base}-{suffix}");
            if !entries.contains_key(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }
}

pub fn make_hash(name: &str, size: u64, mime: &str, file_unique_id: &str) -> String {
    let input = format!("{name}{size}{mime}{file_unique_id}");
    format!("{:x}", md5::compute(input.as_bytes()))
}
