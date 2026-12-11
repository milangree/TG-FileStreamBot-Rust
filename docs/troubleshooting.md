# 故障排查

按现象对照处理。通用准备见[部署文档](README.md#通用准备)，验收步骤见[部署验收](operations.md#部署验收)。

| 现象 | 原因 | 处理 |
|---|---|---|
| 启动报 `409 Conflict` | 设置了 webhook，或运行了多个实例 | 调用 `deleteWebhook`，确认只有一个进程 |
| 启动报 `address already in use` / 端口 8080 被占用 | 宿主机上已有服务监听该端口 | `ss -ltnp \| grep :8080` 或 `docker ps` 找到占用；Docker 用 `HOST_PORT=8081 docker compose up -d`，本机/systemd 改 `PORT` 后重启 |
| `401 Unauthorized` | `BOT_TOKEN` 错误或已吊销 | 在 BotFather 重新签发令牌 |
| 启动提示 `LOG_CHANNEL` 不是有效对话 ID | 填了用户名或非 `-100` 数字 | 按[准备归档频道](README.md#准备归档频道)重新获取 |
| 机器人不响应文件 | 用户不在 `ALLOWED_USERS`，或已暂停接收 | 检查白名单与 `/admin` 面板状态 |
| 回复链接是 `localhost` | `PUBLIC_URL` 未配置 | 设为公网地址并重启；机器人回复中的链接会带本机地址提示 |
| 日志报 `CHANNEL_INVALID`（`channels.getMessages`） | 机器人 MTProto 会话拿不到频道 `access_hash`，只有 ambient 权限；旧索引没有发送者源消息 ID 时会回退频道读取并失败 | 升级到 v0.0.2+ 后重新发送文件；新索引会记录源消息，旧链接会扫描发送者最近 100 条消息尝试自动修复，失败则重新发送 |
| 播放/下载失败，上传者收到“文件读取失败”通知 | 发送者删除了原消息、网络受限或并发已满 | 按通知原因与 token 查日志；确认原消息未被删除，检查出站 443 |
| 链接 404 | 令牌不在索引中：索引被清空或换了目录 | 确认 `INDEX_FILE` 指向持久路径；归档消息仍可手动查找 |
| 播放卡顿后中断 | 反向代理缓冲或超时 | Nginx 关闭 `proxy_buffering`，放宽 `proxy_read_timeout` |
| 返回 416 | 请求范围超出文件大小 | 客户端问题；用 `curl -r 0-1023` 复测 |
| 返回 503 或 429 | 管理员暂停服务、全局并发已满，或同一文件的并发连接超过公平份额 | 打开 `/admin` 恢复；返回 429 时减少下载器连接数或稍后重试；返回 503 时检查 `STREAM_CONCURRENCY` |
| 容器日志报 SQLite 只读 | 绑定目录属主不是 `10001` | `sudo chown -R 10001:10001 ./data` |
| `docker compose pull` denied | 云包为私有 | 打开[云包页面](https://github.com/users/milangree/packages/container/tg-filestreambot-rust)改为 Public，或 `docker login ghcr.io` |
| 子 Bot 显示“等待归档频道上下文” | 子 Bot 会话尚未拿到该频道的 `access_hash`，或未加入归档频道 | 将每个子 Bot 加入 `LOG_CHANNEL` 并授予读取权限；等待下一条归档消息让过滤更新流预热。若已看到“媒体工作器已就绪”，它即可承接已有索引的频道消息 |
| 长文件后段变慢或重试耗尽 | 旧实现按整个响应累计重试，长传输偶发错误会耗尽预算；Telegram 也可能按连接限速 | 升级到 v0.0.12；成功分片会重置连续重试计数。用管理员面板调整 64/128/256/512 KiB，并从 `已加载流媒体设置` 与 `媒体传输结束` 日志核验有效值和平均吞吐 |
| 日志中 `source=admin_settings_file` 与环境变量不同 | `ADMIN_SETTINGS_FILE` 已存在，JSON 设置优先 | 在机器人“性能配置”调整，或备份后删除设置文件再重启以重新读取 `STREAM_*` 环境默认值 |
| 重启后全部链接失效 | 数据目录未挂载持久卷 | 挂载 `/app/data` 后重新发送文件 |
| 首启动长时间无响应 | 服务器无法直连 Telegram | 检查出站 443 与 DNS；MTProto 需要访问 Telegram 数据中心 |
| 时间漂移导致连接失败 | 系统时钟偏差过大 | 启用 NTP 同步 |
| `cargo build` 报 libsqlite3/clang 缺失 | 未安装原生构建依赖 | 按[源码运行](deploy-local.md#安装构建依赖)安装依赖 |

## 收集诊断信息

```sh
# systemd 部署
journalctl -u tg-filestreambot --since '30 min ago' --no-pager

# Docker 部署
docker compose logs --tail=200

# 健康检查
curl -sS http://127.0.0.1:8080/health

# 配置与工作器核验（systemd）
journalctl -u tg-filestreambot --since '10 min ago' --no-pager | grep -E '已加载流媒体设置|媒体工作器|媒体传输结束'
```

提交问题时请附：部署方式、系统与架构、`RUST_LOG=debug` 日志片段，并务必抹掉 `BOT_TOKEN`、`API_HASH` 等凭据。

## 相关文档

- [部署文档索引](README.md)
- [运维：升级与备份](operations.md)