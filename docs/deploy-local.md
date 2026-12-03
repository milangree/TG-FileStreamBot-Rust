# 方式一：源码直接运行

适合本机开发、调试和临时试用。前置凭据见[通用准备](README.md#通用准备)。

## 安装构建依赖

Debian/Ubuntu：

```sh
sudo apt-get update
sudo apt-get install -y build-essential clang libclang-dev cmake pkg-config libsqlite3-dev git
```

Fedora/RHEL 系：

```sh
sudo dnf install -y gcc gcc-c++ clang clang-devel cmake pkgconf-pkg-config sqlite-devel git
```

## 安装 Rust

需要 Rust 1.89 或更新版本：

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustc --version   # 确认 >= 1.89
```

## 获取代码并配置

```sh
git clone https://github.com/milangree/TG-FileStreamBot-Rust.git
cd TG-FileStreamBot-Rust
cp env.example fsb.env
```

编辑 `fsb.env`，至少填写 `API_ID`、`API_HASH`、`BOT_TOKEN`、`LOG_CHANNEL`、`PUBLIC_URL`，建议同时填写 `ADMIN_IDS`。

程序启动时会自动读取当前目录的 `.env`（通过 `dotenvy`），也可以手动导出变量：

```sh
set -a
. ./fsb.env
set +a
```

## 运行

```sh
cargo run --release
```

首次启动会用机器人令牌登录 MTProto 并创建 `data/bot.session`。如果配置了 `DOWNLOAD_BOT_TOKENS`，还会为每个子 Bot 创建 `data/bot.session.worker-<token-hash>` 独立会话；这些子 Bot 只承接媒体读取。看到 HTTP 服务开始监听的日志后即可访问。

## 验证

```sh
curl -fsS http://127.0.0.1:8080/health   # 应输出 ok
```

随后在 Telegram 私聊机器人发送 `/start`，再发送一个文件，机器人会回复在线播放与下载链接。

## 停止

前台运行用 `Ctrl+C`。程序处理 `SIGINT`/`SIGTERM`，会正常关闭并保存会话与索引。

## 相关文档

- 长期运行：[源码 + systemd](deploy-systemd.md)
- 公网 HTTPS：[反向代理](reverse-proxy.md)
- 上线自检：[部署验收](operations.md#部署验收)