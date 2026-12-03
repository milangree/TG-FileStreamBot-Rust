# 方式三：预编译二进制 + systemd

适合不想安装 Rust 工具链的服务器。每次推送版本标签都会构建 Linux GNU 二进制。前置凭据见[通用准备](README.md#通用准备)。

## 选择架构

| 机器架构 | 发行包标签 | 底层 Rust target |
|---|---|---|
| x86_64 / amd64 | `linux-amd64` | `x86_64-unknown-linux-gnu` |
| aarch64 / arm64 | `linux-arm64` | `aarch64-unknown-linux-gnu` |

发布文件名使用 `linux-amd64` / `linux-arm64`。`unknown` 只是 Rust target 三元组中的 vendor 字段（表示不指定厂商），并非“系统未知”或“不受支持”；下载时以发行包标签为准。

用 `uname -m` 确认。官方二进制在 Ubuntu 24.04 上构建，要求 glibc 2.39+（Ubuntu 24.04、Debian 13 等）；Debian 12 / Ubuntu 22.04 等旧系统请改用云包镜像，或在目标机本地编译。系统还需提供 SQLite 运行库。

## 下载并校验

```sh
VERSION=v0.0.12
TARGET=linux-amd64     # arm64 换成 linux-arm64
BASE="https://github.com/milangree/TG-FileStreamBot-Rust/releases/download/$VERSION"
curl -fLO "$BASE/tg-filestreambot-$VERSION-$TARGET.tar.gz"
curl -fLO "$BASE/tg-filestreambot-$VERSION-$TARGET.tar.gz.sha256"
sha256sum -c "tg-filestreambot-$VERSION-$TARGET.tar.gz.sha256"
tar -xzf "tg-filestreambot-$VERSION-$TARGET.tar.gz"
```

解压目录包含可执行文件 `tg-filestreambot`、`README.md`、`LICENSE`、`env.example` 与 `docs/`。

## 安装运行时依赖

```sh
# Debian/Ubuntu
sudo apt-get install -y libsqlite3-0 ca-certificates

# Fedora/RHEL
sudo dnf install -y sqlite-libs ca-certificates
```

## 安装为服务

```sh
sudo mkdir -p /opt/tg-filestreambot/data
sudo install -m 755 "tg-filestreambot-$VERSION-$TARGET/tg-filestreambot" /opt/tg-filestreambot/tg-filestreambot
sudo install -m 600 "tg-filestreambot-$VERSION-$TARGET/env.example" /opt/tg-filestreambot/fsb.env
sudo editor /opt/tg-filestreambot/fsb.env
```

配置 `DOWNLOAD_BOT_TOKENS` 后，把每个子 Bot 加入归档频道；公开频道可填写 `LOG_CHANNEL_USERNAME`（不带 `@`）以便媒体 Bot 冷启动解析频道引用。

systemd unit 与[方式二的 3.3 节](deploy-systemd.md#创建-systemd-服务)相同，创建后执行 `daemon-reload` 并 `enable --now`。

## 安装前前台试运行

```sh
cd /opt/tg-filestreambot
sudo set -a; . ./fsb.env; set +a
sudo -E ./tg-filestreambot
```

## 相关文档

- 从源码编译：[源码 + systemd](deploy-systemd.md)
- 一条命令装好：[install.sh](deploy-installer.md)
- 升级二进制：[运维](operations.md#升级)