# 部署文档

本目录按「部署方式」拆分为相互独立的文档，选择一种读完即可上线；反向代理、运维和排障是公共章节，任何方式都可按需查阅。

适用版本：`0.0.x`。仓库地址：<https://github.com/milangree/TG-FileStreamBot-Rust>。

## 文档索引

| 文档 | 内容 |
|---|---|
| [deploy-local.md](deploy-local.md) | 方式一：本机源码直接运行，适合开发与试用 |
| [deploy-systemd.md](deploy-systemd.md) | 方式二：源码编译后交给 systemd 长期运行 |
| [deploy-binary.md](deploy-binary.md) | 方式三：下载预编译二进制 + systemd，无需 Rust 工具链 |
| [deploy-installer.md](deploy-installer.md) | 方式四：`install.sh` 中文菜单，一键安装与日常运维 |
| [deploy-docker.md](deploy-docker.md) | 方式五至方式七：云包 Compose、本地构建镜像、`docker run` |
| [deploy-platforms.md](deploy-platforms.md) | 方式八：容器平台 / 云托管 / Kubernetes，及平台架构支持 |
| [reverse-proxy.md](reverse-proxy.md) | Nginx、Caddy、Cloudflare Tunnel、直连 IP 与内网 |
| [operations.md](operations.md) | 备份、升级、恢复、卸载与部署验收 |
| [troubleshooting.md](troubleshooting.md) | 常见故障现象、原因与处理 |

## 选择部署方式

| 场景 | 推荐方式 |
|---|---|
| 本机开发、临时试用 | [源码直接运行](deploy-local.md) |
| 单机 Linux，希望用系统服务管理 | [源码 + systemd](deploy-systemd.md) 或 [二进制 + systemd](deploy-binary.md) |
| 不想手工配置，Linux 一键部署 | [`install.sh`](deploy-installer.md)（云包或 systemd 二选一） |
| 想用官方云包、避免本地编译 | [云包 Compose](deploy-docker.md#云包部署docker-compose--ghcr-镜像) |
| 已有 Docker、需要改源码 | [本地构建镜像](deploy-docker.md#本地构建镜像可选) |
| 单容器、不写 compose 文件 | [`docker run`](deploy-docker.md#docker-run-单容器) |
| 托管平台（需要持久卷、单副本） | [容器平台 / 云托管](deploy-platforms.md) |
| 需要 HTTPS 域名 | [反向代理](reverse-proxy.md) |

> 无论哪种方式，同一时间都只能运行**一个实例**：机器人使用 Bot API 长轮询 `getUpdates`，多实例会互相抢占并出现 `409 Conflict`。程序不需要横向扩容，单实例即可串行消费更新。

## 通用准备

以下凭据和配置与部署方式无关，先准备好再选部署方式。

### 创建机器人

1. 在 Telegram 中打开 [@BotFather](https://t.me/BotFather)，发送 `/newbot`。
2. 记录返回的机器人令牌（形如 `123456789:AA...`），对应 `BOT_TOKEN`。
3. 不需要设置 webhook；若之前设置过，先删除，否则长轮询会报 409：

   ```sh
   curl -fsS "https://api.telegram.org/bot<BOT_TOKEN>/deleteWebhook?drop_pending_updates=false"
   ```

### 获取 API ID 与 API 哈希

1. 打开 <https://my.telegram.org>，登录后进入 **API development tools**。
2. 创建应用，记录 `api_id` 与 `api_hash`，对应 `API_ID`、`API_HASH`。
3. 这两个值是应用级凭据，与机器人令牌不同，三者都需要。

### 准备归档频道

1. 新建私有频道（推荐），或使用已有频道。
2. 把机器人添加为管理员，勾选**发布消息**。归档通过 Bot API 复制原消息完成；新版流式读取优先走发送者私聊中的原消息，不再依赖「读取消息历史」权限（仍建议勾选，便于频道侧排查）。
3. 获取频道 ID：
   - 公开频道：`curl "https://api.telegram.org/bot<BOT_TOKEN>/getChat?chat_id=@频道用户名"`，返回的 `id` 即为频道 ID。
   - 私有频道：在任意频道消息上「复制链接」，得到 `https://t.me/c/1234567890/5`，中间数字前加 `-100`，即 `-1001234567890`。
4. 填入 `LOG_CHANNEL`，必须是 `-100` 开头的数字，不能是频道用户名。
5. 如果配置了 `DOWNLOAD_BOT_TOKENS`，把每个子 Bot 也加入该频道并授予读取消息权限。子 Bot 仅承接下载、在线播放和在线预览，不处理命令、文件归档或索引；每个子 Bot 会使用独立的 `SESSION_FILE.worker-<token-hash>` 会话。公开频道可同时在 `LOG_CHANNEL_USERNAME` 填用户名（不带 `@`），让每个媒体 Bot 冷启动时独立解析频道 access_hash；私有频道留空并等待新归档消息预热。

### 管理员与白名单

| 变量 | 用途 | 获取方式 |
|---|---|---|
| `ADMIN_IDS` | 允许使用 `/admin` 按钮面板的 Telegram 用户 | 私聊 [@userinfobot](https://t.me/userinfobot) 获取数字 ID；多个用逗号分隔 |
| `ALLOWED_USERS` | 允许发送文件并生成链接的用户 | 同上；留空表示允许所有人 |

`ADMIN_IDS` 留空时管理面板完全关闭，不会退化为所有人可管理。

### 网络与地址

- `HOST`/`PORT` 决定 HTTP 监听地址，默认 `0.0.0.0:8080`。
- `PUBLIC_URL` 是机器人回复中使用的公网基础地址，**末尾不要带斜杠**，必须与实际访问地址一致。
- 直接暴露端口时：`PUBLIC_URL=http://服务器IP:8080`，并在安全组或防火墙放行该端口。
- 使用 HTTPS 时：`PUBLIC_URL=https://files.example.com`，应用不做 TLS，交给[反向代理](reverse-proxy.md)。
- 应用提供 `GET /health`，返回 `ok`，可用于探活。

### 数据目录

运行时会写入三类文件，默认位于 `data/`：

| 文件 | 变量 | 说明 |
|---|---|---|
| `bot.session` | `SESSION_FILE` | 主 Bot MTProto 登录会话（SQLite），丢失后需重新登录 |
| `bot.session.worker-<token-hash>` | 自动生成 | 子 Bot 独立 MTProto 会话；备份、迁移或清理时必须与对应子 Bot token 一起处理 |
| `files.json` | `INDEX_FILE` | 链接令牌 → 归档频道消息 ID 与发送者源消息 ID 的索引 |
| `admin-settings.json` | `ADMIN_SETTINGS_FILE` | 管理面板持久化设置 |
| `auth.json` | `AUTH_SETTINGS_FILE` | 用户授权数据与白名单模式 |

容器部署时这些路径必须落在持久卷上，否则容器重建后旧链接全部 404。

## 下一步

- 需要 HTTPS：部署完成后看[反向代理](reverse-proxy.md)。
- 上线前自检：看[部署验收](operations.md#部署验收)。
- 遇到问题：看[故障排查](troubleshooting.md)。