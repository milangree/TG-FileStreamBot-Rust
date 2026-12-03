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
    /// Bot API 文件标识；有值时优先用 Bot API 下载，避开 MTProto 频道 access_hash 问题。
    #[serde(default)]
    pub file_id: String,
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

    /// 查找同一文件的已有条目；按 Telegram 文件唯一 ID 判定重复。
    /// 优先返回最早的一批（短 token 优先），确保重复上传始终返回第一次生成的链接。
    pub async fn find_duplicate(&self, file_unique_id: &str) -> Option<FileEntry> {
        let entries = self.entries.read().await;
        entries
            .values()
            .filter(|entry| entry.file_unique_id == file_unique_id)
            .min_by(|a, b| token_rank(&a.token).cmp(&token_rank(&b.token)))
            .cloned()
    }

    /// 列出同一文件（按 Telegram 文件唯一 ID）的全部条目，按首次生成顺序排列。
    pub async fn list_by_file_unique_id(&self, file_unique_id: &str) -> Vec<FileEntry> {
        let entries = self.entries.read().await;
        let mut matched: Vec<FileEntry> = entries
            .values()
            .filter(|entry| entry.file_unique_id == file_unique_id)
            .cloned()
            .collect();
        matched.sort_by(|a, b| token_rank(&a.token).cmp(&token_rank(&b.token)));
        matched
    }

    /// 按 token 删除条目，返回是否删除成功。
    pub async fn remove(&self, token: &str) -> Result<bool> {
        let mut entries = self.entries.write().await;
        if entries.remove(token).is_none() {
            return Ok(false);
        }
        let bytes = serde_json::to_vec_pretty(&*entries)?;
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes)
            .await
            .with_context(|| format!("写入索引文件失败：{}", temporary.display()))?;
        fs::rename(&temporary, &self.path)
            .await
            .with_context(|| format!("替换索引文件失败：{}", self.path.display()))?;
        Ok(true)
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
    use super::token_rank;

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
}
