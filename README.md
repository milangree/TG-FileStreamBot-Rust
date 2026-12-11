# TG-FileStreamBot（Rust 版）

[EverythingSuckz/TG-FileStreamBot](https://github.com/EverythingSuckz/TG-FileStreamBot) 的 Rust 重写版，采用 AGPL-3.0-or-later 许可证。机器人接收 Telegram 私聊中的文件，将文件归档到指定频道，并生成支持续传的在线播放与下载链接。

## 功能

- 通过 Bot API 长轮询接收文件，支持管理员在机器人内动态增删授权用户、设置授权时长，以及按文件类型（图片、视频、文档、压缩包、音频等）开关接收任务。
- 使用 Grammers 的 MTProto 会话分块读取媒体：优先读取发送者私聊中的原始消息，归档频道作为备份，避开机器人无法解析频道 `access_hash` 导致的 `CHANNEL_INVALID`。
- 长下载按连续分片重试，成功分片会重置重试预算并记录吞吐；可配置多个仅承接媒体传输的子 Bot 并发分流，主 Bot 仍独占 Bot API 消息处理。
- 支持文档、照片、视频、音频、动画、贴纸、语音和圆形视频。
- 回复以三行等宽文本给出文件名、文件大小和下载地址，并附带一个「下载」内联按钮；下载地址只含随机 hash，文件名由服务端 `Content-Disposition` 自动识别，所有输出不使用表情符号。
- 提供 `/stream/{token}` 和 `/download/{token}` 的 `GET`、`HEAD` 接口，兼容旧版 `/stream/{token}/{filename}` 和 `/download/{token}/{filename}` 路径。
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
| `HASH_LENGTH` | 否 | `6` | 链接令牌初始长度（最低 5，无上限）；首次初始化后可在管理员面板实时调整，新设置仅用于之后收到的文件 |
| `SESSION_FILE` | 否 | `data/bot.session` | Grammers SQLite 会话文件 |
| `INDEX_FILE` | 否 | `data/files.json` | 持久化链接索引文件 |
| `ADMIN_IDS` | 否 | 空 | 管理员 Telegram 用户 ID，多个以逗号分隔；留空时禁用 `/admin` 管理面板 |
| `ADMIN_SETTINGS_FILE` | 否 | `data/admin-settings.json` | 管理面板设置持久化文件 |
| `AUTH_SETTINGS_FILE` | 否 | `data/auth.json` | 用户授权数据持久化文件 |
| `ALLOWED_USERS` | 否 | 空 | 以逗号分隔的 Telegram 用户 ID；首次启动用于初始化授权数据，之后请通过机器人命令动态管理 |
| `STREAM_CONCURRENCY` | 否 | `4` | 同时进行的最大流响应数；单个文件最多占用约三分之二并发，至少为其他资源保留一个并发位，避免一个资源占满后其他资源无法播放或下载 |
| `STREAM_TIMEOUT_SEC` | 否 | `30` | Telegram 每次读取的超时时间 |
| `STREAM_MAX_RETRIES` | 否 | `3` | Telegram 媒体读取失败后的连续重试次数 |
| `STREAM_CHUNK_SIZE_BYTES` | 否 | `524288` | Grammers 分片大小；必须为 4096 的整数倍，范围 4096–524288；仅在 `ADMIN_SETTINGS_FILE` 首次创建时作为初始值 |
| `DOWNLOAD_BOT_TOKENS` | 否 | 空 | 仅承接下载、在线播放和在线预览的子 Bot 令牌，多个用逗号分隔；主 Bot 继续处理所有 Bot API 更新 |
| `LOG_CHANNEL_USERNAME` | 否 | 空 | 公开归档频道用户名（不带 `@`），用于各媒体 Bot 冷启动解析频道引用；私有频道可留空 |
| `LINK_SIGNING_SECRET` | 否 | 空 | HMAC-SHA256 临时链接密钥；留空保持旧版永久链接 |
| `LINK_SIGNING_TTL_SEC` | 否 | `86400` | 临时链接有效期（秒） |
| `LINK_SIGNING_BIND_USER` | 否 | `false` | 是否将 Telegram 用户 ID 绑定到签名链接；绑定后链接需带 `uid` 参数 |
| `ALLOW_LEGACY_LINKS` | 否 | `true` | 签名开启后是否继续接受无签名旧链接 |
| `PER_USER_STREAM_LIMIT` | 否 | `0` | 单用户同时流请求上限；`0` 表示不限 |
| `PER_USER_UPLOAD_LIMIT` | 否 | `0` | 单用户同时上传上限；`0` 表示不限 |
| `DAILY_UPLOAD_COUNT_LIMIT` | 否 | `0` | 单用户每日上传文件数上限；`0` 表示不限 |
| `DAILY_UPLOAD_BYTES_LIMIT` | 否 | `0` | 单用户每日上传字节数上限；`0` 表示不限 |
| `FILE_EXPIRY_SEC` | 否 | `0` | 文件链接与索引保留秒数；`0` 表示永久，过期后自动移除索引 |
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

## 交互与命令

机器人仅保留四个文本命令入口，其余操作全部通过按钮完成，并支持多层级嵌套配置。发送文件后，机器人会按媒体格式生成操作按钮：视频提供在线播放与下载，压缩包、文档及其他无法在线预览的格式仅提供下载：

| 命令 | 作用 |
|---|---|
| `/start` | 主菜单；内置权限校验，自动区分管理员、授权用户/白名单用户、普通用户三类身份并展示对应入口 |
| `/help` | 使用说明 |
| `/info` | 固定展示当前用户的个人信息（姓名、用户名、用户 ID、身份、授权状态） |
| `/admin` | 管理面板（仅管理员可用） |

管理面板分为多个分类：**服务开关**、**性能配置**、**运行策略**、**链接与配额**、**接收类型**、**用户授权**和**分流 Bot**。管理员可在面板调整流并发、超时、重试、分片大小、链接令牌长度、签名链接 TTL 与用户绑定、旧链接兼容、用户并发/每日上传额度及文件保留时间；运行时策略保存后立即生效。令牌长度只影响新归档文件，已有链接保持不变。HMAC 密钥仍由部署环境中的 `LINK_SIGNING_SECRET` 管理，聊天面板不会显示密钥。

**用户授权**：在「用户授权」页面点击「授权用户」或「取消授权」后，按提示发送用户 ID 完成；授权可附带时长（如 `123456 7d`）。页面同时提供授权列表和白名单模式开关。授权数据保存在 `AUTH_SETTINGS_FILE`，首次启动时 `ALLOWED_USERS` 会初始化授权数据并开启白名单模式，之后以文件为准。

**分流 Bot 管理**：在管理员私聊面板添加 BotFather token 后，系统会校验 Bot 身份并加入媒体工作池；令牌保存在 `ADMIN_SETTINGS_FILE`，面板和日志不会回显。管理员可为目标群组/频道生成邀请链接，由群组/频道管理员将分流 Bot 加入，再让主 Bot 提升其管理员权限；主 Bot 自身须已具备相应管理权限。面板可查看 Bot ID 和接入状态，并删除/停用分流 Bot；运行中的传输会完成后退出工作池。`DOWNLOAD_BOT_TOKENS` 仍支持启动时配置。分流 Bot 用于读取固定 `LOG_CHANNEL` 中的媒体，目标群组/频道的接入流程不会更改归档频道。

管理面板与凭据输入只在管理员私聊中工作。分流 Bot token 属于敏感凭据；备份 `ADMIN_SETTINGS_FILE` 时按密钥文件保护。旧版设置文件缺少新字段时会使用对应缺省值。监听地址与端口、`PUBLIC_URL`、Bot API/MTProto 身份与令牌、归档频道、数据文件路径、`ADMIN_IDS` 和 `LINK_SIGNING_SECRET` 由部署配置提供；修改这些值后需重启服务，凭据只在部署环境中管理。

所有页面禁用表情符号，仅使用文字与 `[开]/[关]` 状态标记。设置保存在 `ADMIN_SETTINGS_FILE`，`ADMIN_IDS` 留空时管理功能关闭。

**媒体工作器与配置来源**：主 Bot 负责唯一的 Bot API 长轮询、命令、按钮和文件归档；`DOWNLOAD_BOT_TOKENS` 中的子 Bot 不接收命令、不建索引，只承接下载、在线播放和在线预览的 MTProto 媒体读取。每个子 Bot 使用独立的 `SESSION_FILE.worker-<token-hash>` 会话，可与主 Bot 并发传输。所有子 Bot 都必须加入 `LOG_CHANNEL` 并具有读取频道消息的权限；公开频道建议同时填写 `LOG_CHANNEL_USERNAME`，各媒体 Bot 可在冷启动时独立解析带 access_hash 的频道引用；私有频道未解析时会等待该 Bot 收到新的归档频道更新后预热。`ADMIN_SETTINGS_FILE` 存在时，其中的设置优先于环境变量；首次创建时使用 `STREAM_*` 环境默认值。启动日志 `已加载流媒体设置` 会打印 `source`、有效分片大小、并发、超时和重试值；`主 Bot 与子 Bot 媒体工作器已初始化` 会打印总数与已就绪数，未就绪的子 Bot 不会被分配任务；每次传输结束会打印工作器与平均吞吐，便于核验实际生效配置。视频的“在线播放”按钮会打开轻量 HTML5 播放器页面，继续通过现有 `/stream` Range 接口读取媒体；旧的 `/stream/{token}` 直链保持可用。工作器每 30 秒检查 Telegram 连接、更新流和频道引用；异常工作器会被临时停用，传输失败后系统切换到其他健康工作器，并从当前 Range 偏移续传。更新流意外关闭的工作器会保持停用，需重启服务恢复。

**链接撤销与访问记录**：管理员可在「链接审计」中输入文件 token 查看有效、已撤销或已过期状态，以及最近访问时间、请求次数、计入字节数和状态码摘要，也可撤销或恢复链接。撤销后的 `/stream`、`/download` 请求返回 `410 Gone`；恢复只解除撤销，已经过期的文件仍不可访问。访问摘要在请求路径内存更新，由后台周期任务和服务优雅退出时持久化；旧索引缺少这些字段时按空摘要兼容加载。

## 选项式安装与运维

脚本菜单与各操作细节见 [install.sh 文档](docs/deploy-installer.md)。

```sh
curl -fsSL https://raw.githubusercontent.com/milangree/TG-FileStreamBot-Rust/main/install.sh -o install.sh
chmod +x install.sh
sudo ./install.sh
```

脚本菜单提供云包或 Linux 二进制/systemd 安装、重启、暂停/恢复、停止/启动、更新、查看实时日志、修改配置、按 CPU 和内存自动设置流并发、卸载。安装前会在 `/opt/tg-filestreambot/fsb.env` 生成配置模板；首次启动前请填入 Telegram 凭据和 `ADMIN_IDS`。菜单第 9 项实时查看容器或 systemd 日志，第 10 项直接编辑 `fsb.env` 并在保存后询问是否重启。卸载时可选择保留或删除配置与数据。

## 从 Go 版本迁移

本版本会创建新的 SQLite MTProto 会话和 JSON 链接索引。可参考原 Go 版 `fsb.env`，将 `API_ID`、`API_HASH`、`BOT_TOKEN`、`LOG_CHANNEL`、`PORT`、`HASH_LENGTH` 和 `ALLOWED_USERS` 等值填入新的 `fsb.env`。请分别保留旧版 Go 会话和日志。旧链接需要对应的旧令牌与消息映射；新收到的文件会自动写入索引。新令牌根据文件名、十进制大小、MIME 类型和 Telegram 文件身份生成，默认显示前六位；长度可设置为至少 5 的任意值且不设上限，发生冲突时会继续延长令牌。

## 许可证

采用 AGPL-3.0-or-later。详见 [LICENSE](LICENSE)。

## GitHub 自动构建与发布

工作流位于 `.github/workflows/`：`main` 或 `master` 上涉及 Cargo 配置、`src/`、Docker 部署、环境模板、安装脚本或工作流本身的推送，以及 Pull Request，会自动检查 Rust 格式、运行测试并编译发布版本。仅修改 README 与 `docs/` 不会触发 CI。推送形如 `v0.0.12` 的版本标签后，会自动创建 GitHub Release，并构建以下 Linux GNU 二进制包：

- `linux-amd64`（x86_64）
- `linux-arm64`（aarch64）

文件名使用简化的发行包标签：`linux-amd64` 底层对应 Rust target `x86_64-unknown-linux-gnu`，`linux-arm64` 对应 `aarch64-unknown-linux-gnu`。每个压缩包包含可执行文件、本说明、`docs/` 部署文档、许可证和 `env.example`，同时提供 `.sha256` 校验文件。下载后：

```sh
VERSION=v0.0.12
sha256sum -c tg-filestreambot-$VERSION-linux-amd64.tar.gz.sha256
tar -xzf tg-filestreambot-$VERSION-linux-amd64.tar.gz
```

Linux 二进制在 Ubuntu 24.04 上构建，要求 glibc 2.39+，并需要系统提供 SQLite 运行库；Debian 12 / Ubuntu 22.04 等旧系统请使用 Docker 云包镜像，或在目标机本地编译。

同一标签还会构建并推送 `linux/amd64` 与 `linux/arm64` 多架构云包到 GitHub Container Registry（GHCR），标签为版本号和 `latest`。云包页面：

<https://github.com/users/milangree/packages/container/tg-filestreambot-rust>

```sh
docker pull ghcr.io/milangree/tg-filestreambot-rust:v0.0.12
```

仓库中的 `docker-compose.yml` 已默认引用云包 `ghcr.io/milangree/tg-filestreambot-rust:latest`，`docker compose pull && docker compose up -d` 即可运行。需要本地构建时使用 `docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build`。如需免登录拉取，请打开云包页面将可见性改为 Public。

创建并推送版本标签：

```sh
git tag v0.0.12
git push origin v0.0.12
```