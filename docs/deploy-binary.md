# 方式三：预编译二进制 + systemd

适合不想安装 Rust 工具链的服务器。每次推送版本标签都会构建 Linux GNU 二进制。前置凭据见[通用准备](README.md#通用准备)。

## 选择架构

| 机器架构 | 发行包 target |
|---|---|
| x86_64 / amd64 | `x86_64-unknown-linux-gnu` |
| aarch64 / arm64 | `aarch64-unknown-linux-gnu` |

用 `uname -m` 确认。二进制基于 Debian bookworm 构建，要求 glibc 2.36+，并需要系统提供 SQLite 运行库。

## 下载并校验

```sh
VERSION=v0.0.1
TARGET=x86_64-unknown-linux-gnu     # arm64 换成 aarch64-unknown-linux-gnu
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