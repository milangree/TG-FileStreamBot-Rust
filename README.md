# TG-FileStreamBot（Rust 版）

[EverythingSuckz/TG-FileStreamBot](https://github.com/EverythingSuckz/TG-FileStreamBot) 的 Rust 重写版，采用 AGPL-3.0-or-later 许可证。机器人接收 Telegram 私聊中的文件，将文件归档到指定频道，并生成支持续传的在线播放与下载链接。

## 功能

- 通过 Bot API 长轮询接收文件，支持管理员在机器人内动态增删授权用户、设置授权时长，以及按文件类型（图片、视频、文档、压缩包、音频等）开关接收任务。
- 使用 Grammers 的 MTProto 会话分块读取媒体：优先读取发送者私聊中的原始消息，归档频道作为备份，避开机器人无法解析频道 `access_hash` 导致的 `CHANNEL_INVALID`。
- 支持文档、照片、视频、音频、动画、贴纸、语音和圆形视频。
- 回复使用 Telegram 原生内联按钮提供「▶️ 在线播放」「⬇️ 下载」，同时以等宽代码块给出可复制链接，文件大小按 B/KB/MB/GB 显示。
- 提供 `/stream/{token}/{filename}` 和 `/download/{token}/{filename}` 的 `GET`、`HEAD` 接口；文件名用于生成可读链接，旧的 `/stream/{token}` 和 `/download/{token}` 链接仍可使用。
- 支持单段 HTTP 字节范围请求，按 HTTP 标准返回 `206 Partial Content`（部分内容）或 `416 Range Not Satisfiable`（范围不可满足），并设置 `Content-Range` 和 `Accept-Ranges`。
- 使用 JSON 文件持久保存链接索引，使用 SQLite 文件持久保存 Telegram 会话，默认位于 `data/`。

## 运行条件

- 由 BotFather 创建的 Telegram 机器人令牌。
- 在 https://my.telegram.org 获取的 Telegram API ID 和 API 哈希。
- 机器人具有发帖和读取权限的 Telegram 频道。将 `LOG_CHANNEL` 设为该频道的 Bot API 聊天 ID（通常形如 `-100...`）。
- 本地编译需要 Rust 1.89 或更新版本；也可以直接使用云包（GHCR 容器镜像），无需本地编译。

凭据的详细获取步骤见[通用准备](docs/README.md#通用准备)。

## 文档

所有部署方式拆分为独立文档，位于 [docs/](docs/README.md)：

| 文档 | 内容 |
|---|---|
| [部署文档索引](docs/README.md) | 方式选型、通用准备、数据目录 |
| [源码直接运行](docs/deploy-local.md) | 本机开发与试用 |
| [源码 + systemd](docs/deploy-systemd.md) | 自行编译并作为系统服务运行 |
| [预编译二进制 + systemd](docs/deploy-binary.md) | 不装 Rust 工具链 |
| [install.sh 一键安装](docs/deploy-installer.md) | 中文菜单，含日常运维 |
| [Docker 部署](docs/deploy-docker.md) | 云包 Compose、本地构建、`docker run` |
| [容器平台](docs/deploy-platforms.md) | 云托管、Kubernetes、平台架构支持 |
| [反向代理](docs/reverse-proxy.md) | Nginx、Caddy、Tunnel、直连与内网 |
| [运维](docs/operations.md) | 备份、升级、恢复、卸载、验收 |
| [故障排查](docs/troubleshooting.md) | 常见现象与处理 |

> 同一时间只能运行一个实例：多实例会争抢 Bot API `getUpdates` 并出现 `409 Conflict`。

## 快速开始（源码）

```sh
cp env.example fsb.env
# 修改 API_ID、API_HASH、BOT_TOKEN、LOG_CHANNEL 和 PUBLIC_URL
set -a
. ./fsb.env
set +a
cargo run --release
```

HTTP 服务监听 `HOST:PORT`。机器人回复中使用 `PUBLIC_URL` 作为公网基础地址；如需 HTTPS，可在服务前配置 TLS 反向代理。服务支持 `SIGINT` 和 `SIGTERM`，会将会话和链接索引写入配置的文件。

### 环境变量

| 变量 | 必填 | 默认值 | 说明 |
|---|---:|---|---|
| `API_ID` | 是 | — | Telegram 应用 ID |
| `API_HASH` | 是 | — | Telegram 应用哈希 |
| `BOT_TOKEN` | 是 | — | BotFather 机器人令牌 |
| `LOG_CHANNEL` | 是 | — | 归档频道的 Bot API 聊天 ID |
| `HOST` | 否 | `0.0.0.0` | HTTP 监听地址 |
| `PORT` | 否 | `8080` | HTTP 监听端口 |
| `PUBLIC_URL` | 否 | `http://localhost:8080` | 生成链接使用的公网基础地址 |
| `HASH_LENGTH` | 否 | `6` | 链接令牌的初始显示长度；发生冲突时自动延长 |
| `SESSION_FILE` | 否 | `data/bot.session` | Grammers SQLite 会话文件 |
| `INDEX_FILE` | 否 | `data/files.json` | 持久化链接索引文件 |
| `ADMIN_IDS` | 否 | 空 | 管理员 Telegram 用户 ID，多个以逗号分隔；留空时禁用 `/admin` 管理面板 |
| `ADMIN_SETTINGS_FILE` | 否 | `data/admin-settings.json` | 管理面板设置持久化文件 |
| `AUTH_SETTINGS_FILE` | 否 | `data/auth.json` | 用户授权数据持久化文件 |
| `ALLOWED_USERS` | 否 | 空 | 以逗号分隔的 Telegram 用户 ID；首次启动用于初始化授权数据，之后请通过机器人命令动态管理 |
| `STREAM_CONCURRENCY` | 否 | `4` | 同时进行的最大流响应数 |
| `STREAM_TIMEOUT_SEC` | 否 | `30` | Telegram 每次读取的超时时间 |
| `STREAM_MAX_RETRIES` | 否 | `3` | Telegram 媒体读取失败后的重试次数 |
| `RUST_LOG` | 否 | `info` | 日志级别过滤器 |

## 云包快速开始

云包发布在 <https://github.com/users/milangree/packages/container/tg-filestreambot-rust>，提供 `linux/amd64` 与 `linux/arm64`。仓库中的 `docker-compose.yml` 默认引用云包，无需本地编译，完整说明见 [Docker 部署](docs/deploy-docker.md)。

```sh
cp env.example fsb.env
# 填写 fsb.env 后运行：
docker compose pull
docker compose up -d
```

容器内服务固定监听 `8080` 端口，宿主机端口默认为 `8080`，可通过 `HOST_PORT` 修改。若 8080 已被占用，用 `HOST_PORT=8081 docker compose up -d`，不要改容器内的 `PORT`。会话和索引保存在命名卷 `tg-filestreambot-data` 中。使用反向代理时，请将 `PUBLIC_URL` 指向公网 HTTPS 地址。健康检查地址为 `/health`。云包为私有时要先改为 Public 或 `docker login ghcr.io`。

## 管理员按钮面板

在 `fsb.env` 的 `ADMIN_IDS` 填入管理员 Telegram 数字用户 ID（多个 ID 用逗号分隔），重启后管理员私聊发送 `/admin` 即可打开按钮面板。面板支持暂停服务或文件接收、切换在线播放和下载、调整最大并发/超时/重试次数、按设备自动调优及恢复默认；点击「接收类型 🗂」可逐项开关图片、视频、文档、压缩包等文件类型的接收。设置保存在 `ADMIN_SETTINGS_FILE`，`ADMIN_IDS` 留空时管理功能关闭。

**用户授权**（管理员私聊直接发送命令，无需重启）：

| 命令 | 作用 |
|---|---|
| `/auth <用户ID> [时长]` | 授权用户；时长写法如 `30m`、`2h`、`7d`，不填为永久授权 |
| `/unauth <用户ID>` | 取消该用户授权 |
| `/authlist` | 查看当前授权列表及剩余时长 |
| `/whitelist` | 切换白名单模式：开启后仅已授权用户可使用机器人，关闭则所有人可用 |

授权数据保存在 `AUTH_SETTINGS_FILE`。首次启动时，`ALLOWED_USERS` 中列出的用户会被写入授权数据并自动开启白名单模式；之后即以文件中的动态数据为准，修改 `ALLOWED_USERS` 不再影响运行状态。过期授权在 `/authlist` 中不再显示，也自动失效。

**文件类型开关**：点击 `/admin` 面板中的「接收类型 🗂」，可单独开启或关闭文档、视频、音频、压缩包、图片、动画、语音、贴纸八类文件。被关闭的类型发送消息时机器人会提示该类型已关闭且不生成链接。

## 选项式安装与运维

脚本菜单与各操作细节见 [install.sh 文档](docs/deploy-installer.md)。

```sh
curl -fsSL https://raw.githubusercontent.com/milangree/TG-FileStreamBot-Rust/main/install.sh -o install.sh
chmod +x install.sh
sudo ./install.sh
```

脚本菜单提供云包或 Linux 二进制/systemd 安装、重启、暂停/恢复、停止/启动、更新、查看实时日志、修改配置、按 CPU 和内存自动设置流并发、卸载。安装前会在 `/opt/tg-filestreambot/fsb.env` 生成配置模板；首次启动前请填入 Telegram 凭据和 `ADMIN_IDS`。菜单第 9 项实时查看容器或 systemd 日志，第 10 项直接编辑 `fsb.env` 并在保存后询问是否重启。卸载时可选择保留或删除配置与数据。

## 从 Go 版本迁移

本版本会创建新的 SQLite MTProto 会话和 JSON 链接索引。可参考原 Go 版 `fsb.env`，将 `API_ID`、`API_HASH`、`BOT_TOKEN`、`LOG_CHANNEL`、`PORT`、`HASH_LENGTH` 和 `ALLOWED_USERS` 等值填入新的 `fsb.env`。请分别保留旧版 Go 会话和日志。旧链接需要对应的旧令牌与消息映射；新收到的文件会自动写入索引。新令牌根据文件名、十进制大小、MIME 类型和 Telegram 文件身份生成，默认显示前六位；发生冲突时会延长令牌。

## 许可证

采用 AGPL-3.0-or-later。详见 [LICENSE](LICENSE)。

## GitHub 自动构建与发布

工作流位于 `.github/workflows/`：`main` 或 `master` 上涉及 Cargo 配置、`src/`、Docker 部署、环境模板、安装脚本或工作流本身的推送，以及 Pull Request，会自动检查 Rust 格式、运行测试并编译发布版本。仅修改 README 与 `docs/` 不会触发 CI。推送形如 `v0.0.3` 的版本标签后，会自动创建 GitHub Release，并构建以下 Linux GNU 二进制包：

- `linux-amd64`（x86_64）
- `linux-arm64`（aarch64）

文件名使用简化的发行包标签：`linux-amd64` 底层对应 Rust target `x86_64-unknown-linux-gnu`，`linux-arm64` 对应 `aarch64-unknown-linux-gnu`。每个压缩包包含可执行文件、本说明、`docs/` 部署文档、许可证和 `env.example`，同时提供 `.sha256` 校验文件。下载后：

```sh
VERSION=v0.0.3
sha256sum -c tg-filestreambot-$VERSION-linux-amd64.tar.gz.sha256
tar -xzf tg-filestreambot-$VERSION-linux-amd64.tar.gz
```

Linux 二进制在 Ubuntu 24.04 上构建，要求 glibc 2.39+，并需要系统提供 SQLite 运行库；Debian 12 / Ubuntu 22.04 等旧系统请使用 Docker 云包镜像，或在目标机本地编译。

同一标签还会构建并推送 `linux/amd64` 与 `linux/arm64` 多架构云包到 GitHub Container Registry（GHCR），标签为版本号和 `latest`。云包页面：

<https://github.com/users/milangree/packages/container/tg-filestreambot-rust>

```sh
docker pull ghcr.io/milangree/tg-filestreambot-rust:v0.0.3
```

仓库中的 `docker-compose.yml` 已默认引用云包 `ghcr.io/milangree/tg-filestreambot-rust:latest`，`docker compose pull && docker compose up -d` 即可运行。需要本地构建时使用 `docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build`。如需免登录拉取，请打开云包页面将可见性改为 Public。

创建并推送版本标签：

```sh
git tag v0.0.3
git push origin v0.0.3
```