# Docker 部署（方式五至方式七）

本页覆盖三种容器运行方式，按需选择其一：

| 方式 | 适用场景 |
|---|---|
| [云包 Compose](#云包部署docker-compose--ghcr-镜像) | 默认推荐，直接用 GHCR 官方多架构镜像，无需编译 |
| [本地构建镜像](#本地构建镜像可选) | 需要改源码、使用自己的分支，或无法访问 GHCR |
| [docker run](#docker-run-单容器) | 不维护 compose 文件，或由外部编排注入配置 |

前置凭据见[通用准备](README.md#通用准备)。数据必须放在持久卷，否则重启后会话与旧链接全部丢失。

## 云包部署（Docker Compose + GHCR 镜像）

「云包」指发布在 GitHub Container Registry 的官方多架构镜像，提供 `linux/amd64` 与 `linux/arm64`，标签为版本号与 `latest`。云包页面：

<https://github.com/users/milangree/packages/container/tg-filestreambot-rust>

### 步骤

```sh
mkdir tg-filestreambot && cd tg-filestreambot
curl -fsSL https://raw.githubusercontent.com/milangree/TG-FileStreamBot-Rust/main/docker-compose.yml -o docker-compose.yml
curl -fsSL https://raw.githubusercontent.com/milangree/TG-FileStreamBot-Rust/main/env.example -o fsb.env
editor fsb.env                      # 填凭据、频道、PUBLIC_URL、ADMIN_IDS
docker compose pull
docker compose up -d
docker compose logs -f
```

仓库内的 `docker-compose.yml` 默认引用云包 `ghcr.io/milangree/tg-filestreambot-rust:latest`，无需 clone 源码、也不会触发本地构建。

### 行为说明

- 容器内固定监听 `8080`，宿主机端口为 `${HOST_PORT:-8080}`。
- 会话、索引、管理设置、用户授权数据写入命名卷 `tg-filestreambot-data`（挂载到 `/app/data`）。
- `HOST`、`PORT`、`SESSION_FILE`、`INDEX_FILE`、`ADMIN_SETTINGS_FILE`、`AUTH_SETTINGS_FILE` 已固定为容器内取值；修改宿主机端口请用 `HOST_PORT`。
- 若宿主机 8080 已被占用，只需换映射端口，容器内仍保持 8080：`HOST_PORT=8081 docker compose up -d`。
- 重启策略 `unless-stopped`，健康检查地址 `http://127.0.0.1:8080/health`。
- 通过 `DOWNLOAD_BOT_TOKENS` 配置的子 Bot 仅执行媒体传输；公开归档频道可设置 `LOG_CHANNEL_USERNAME` 让子 Bot 冷启动解析 access_hash，私有频道需先加入频道并等待归档更新预热。

### 镜像拉取权限

云包默认继承仓库可见性，可能是私有。若 `docker compose pull` 返回 `denied`：

```sh
# 方式 A：打开云包页面 → Package settings → Change visibility → Public
# 方式 B：使用带 read:packages 的令牌登录
echo "$GITHUB_TOKEN" | docker login ghcr.io -u <用户名> --password-stdin
```

### 标签选择

| 标签 | 含义 |
|---|---|
| `latest` | 最近一次标签发布 |
| `v0.0.12` 等版本号 | 固定版本，生产环境建议锁定 |

锁定版本时，把 `docker-compose.yml` 中 `image:` 的值改为 `ghcr.io/milangree/tg-filestreambot-rust:v0.0.12` 即可。

### 常用命令

```sh
docker compose ps
docker compose logs -f --tail=200
docker compose restart
docker compose down            # 保留命名卷
docker compose down -v         # 连数据一起删除，旧链接将全部失效
```

## 本地构建镜像（可选）

需要改源码、使用自己的分支，或在无法访问 GHCR 的环境中运行时，可以本地构建。

### 步骤

```sh
git clone https://github.com/milangree/TG-FileStreamBot-Rust.git
cd TG-FileStreamBot-Rust
cp env.example fsb.env
editor fsb.env
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
docker compose logs -f
```

`docker-compose.build.yml` 是 override 文件：为同一服务追加 `build: .` 并把镜像标记为 `tg-filestreambot-rust:local`。基础 `docker-compose.yml` 保持云包引用，两者叠加即可在本地构建并运行。

### 说明

- 构建阶段会安装 clang/cmake/libsqlite3 等原生依赖，首次构建耗时数分钟。
- 本地镜像不会随上游更新自动变化，需要重新执行 `--build`。
- 无外网环境可先在有网机器上 `docker save` 云包再 `docker load`。

## docker run 单容器

适合不想维护 compose 文件、或由外部编排工具注入配置的场景。

### 命名卷

```sh
docker run -d --name tg-filestreambot \
  --restart unless-stopped \
  --env-file fsb.env \
  -e HOST=0.0.0.0 -e PORT=8080 \
  -e SESSION_FILE=/app/data/bot.session \
  -e INDEX_FILE=/app/data/files.json \
  -e ADMIN_SETTINGS_FILE=/app/data/admin-settings.json \
  -e AUTH_SETTINGS_FILE=/app/data/auth.json \
  -p 8080:8080 \
  -v tg-filestreambot-data:/app/data \
  ghcr.io/milangree/tg-filestreambot-rust:v0.0.12
```

### 绑定目录

```sh
mkdir -p ./data
sudo chown -R 10001:10001 ./data      # 镜像以 UID 10001 运行，必须可写
docker run -d --name tg-filestreambot \
  --restart unless-stopped \
  --env-file fsb.env \
  -e SESSION_FILE=/app/data/bot.session \
  -e INDEX_FILE=/app/data/files.json \
  -e ADMIN_SETTINGS_FILE=/app/data/admin-settings.json \
  -e AUTH_SETTINGS_FILE=/app/data/auth.json \
  -p 8080:8080 \
  -v "$PWD/data:/app/data" \
  ghcr.io/milangree/tg-filestreambot-rust:v0.0.12
```

### 运维命令

```sh
docker logs -f --tail=200 tg-filestreambot
docker restart tg-filestreambot
docker rm -f tg-filestreambot
```

`docker pause` / `docker unpause` 可冻结与恢复进程；`docker stop` 会触发正常关闭并保存会话。

## 相关文档

- 托管平台与 K8s：[容器平台](deploy-platforms.md)
- 公网 HTTPS：[反向代理](reverse-proxy.md)
- 升级云包：[运维](operations.md#升级)