# 方式二：源码编译 + systemd

适合希望自行控制编译产物、又不使用容器的 Linux 服务器。前置凭据见[通用准备](README.md#通用准备)。

## 编译

```sh
git clone https://github.com/milangree/TG-FileStreamBot-Rust.git
cd TG-FileStreamBot-Rust
cargo build --locked --release
```

产物为 `target/release/tg-filestreambot`。

## 安装文件与配置

```sh
sudo mkdir -p /opt/tg-filestreambot/data
sudo install -m 755 target/release/tg-filestreambot /opt/tg-filestreambot/tg-filestreambot
sudo install -m 600 env.example /opt/tg-filestreambot/fsb.env
sudo editor /opt/tg-filestreambot/fsb.env
```

`fsb.env` 中的相对路径（`data/bot.session` 等）以服务工作目录为基准，下面的 unit 已把工作目录固定到安装目录。

## 创建 systemd 服务

新建 `/etc/systemd/system/tg-filestreambot.service`：

```ini
[Unit]
Description=Telegram 文件流机器人
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/opt/tg-filestreambot
EnvironmentFile=/opt/tg-filestreambot/fsb.env
ExecStart=/opt/tg-filestreambot/tg-filestreambot
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

启用并启动：

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now tg-filestreambot
systemctl status tg-filestreambot --no-pager
journalctl -u tg-filestreambot -f
```

## 说明

- unit 默认以 root 运行，`/opt/tg-filestreambot/data` 由 root 创建即可写入。
- 若改用专用用户运行，需同时 `chown -R` 数据目录，否则 SQLite 会话写入失败。
- 修改 `fsb.env` 后执行 `sudo systemctl restart tg-filestreambot` 生效。
- unit 与[方式三](deploy-binary.md)完全相同，只是 `ExecStart` 的来源不同。

## 相关文档

- 不想装 Rust 工具链：[预编译二进制 + systemd](deploy-binary.md)
- 公网 HTTPS：[反向代理](reverse-proxy.md)
- 升级与卸载：[运维](operations.md)