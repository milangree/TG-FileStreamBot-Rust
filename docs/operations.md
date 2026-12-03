# 升级、备份、恢复与卸载

本页适用于所有部署方式。任何变更前先备份 `data/` 与 `fsb.env`。

## 备份

```sh
# Docker 命名卷
docker run --rm -v tg-filestreambot-data:/data -v "$PWD":/backup alpine \
  tar -czf /backup/tgfsb-data-$(date +%F).tar.gz -C /data .

# 二进制 / systemd 部署
sudo tar -czf tgfsb-data-$(date +%F).tar.gz -C /opt/tg-filestreambot data fsb.env
```

至少保存 `bot.session`、`files.json`、`admin-settings.json`、所有 `bot.session.worker-*` 子 Bot 会话与 `fsb.env`。这些 SQLite 会话含登录凭据，应按密钥对待。

## 升级

| 方式 | 命令 |
|---|---|
| 云包 Compose | `docker compose pull && docker compose up -d` |
| 本地构建 Compose | `git pull && docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build` |
| docker run | `docker pull … && docker rm -f tg-filestreambot && docker run …` |
| systemd（二进制） | 下载新版本 tar.gz、替换可执行文件、`systemctl restart` |
| 源码 systemd | `git pull && cargo build --locked --release`，替换可执行文件后重启 |
| install.sh | 菜单第 8 项 |

升级不会删除数据目录；跨大版本升级前建议先备份。

## 恢复

```sh
docker compose stop
docker run --rm -v tg-filestreambot-data:/data -v "$PWD":/backup alpine \
  sh -c 'rm -rf /data/* && tar -xzf /backup/tgfsb-data-YYYY-MM-DD.tar.gz -C /data'
docker compose start
```

绑定目录部署时，直接把备份解压回 `./data`，并确保属主为容器用户 `10001`。

## 卸载

```sh
# Docker
docker compose down
docker volume rm tg-filestreambot-data    # 确认不再需要索引与会话

# systemd
sudo systemctl disable --now tg-filestreambot
sudo rm -f /etc/systemd/system/tg-filestreambot.service
sudo systemctl daemon-reload
sudo rm -rf /opt/tg-filestreambot
```

## 部署验收

按顺序执行，任何一步失败先看[故障排查](troubleshooting.md)。

```sh
# 1. 进程存活、端口监听
curl -fsS http://127.0.0.1:8080/health          # 期望输出：ok

# 2. 私聊机器人发送 /start，应收到欢迎与用法说明

# 3. 私聊发送一个文件，应收到「在线播放」「下载」按钮

# 4. 校验下载接口与 Range
curl -sI "https://files.example.com/download/<令牌>"    # 200，包含 accept-ranges: bytes
curl -s -o /dev/null -w '%{http_code}\n' -r 0-1023 \
  "https://files.example.com/download/<令牌>"            # 206

# 5. HEAD 不返回响应体
curl -sI "https://files.example.com/stream/<令牌>"

# 6. 核验有效配置来源、分片大小与媒体工作器
journalctl -u tg-filestreambot --since '10 min ago' --no-pager | grep -E '已加载流媒体设置|媒体工作器已连接|媒体工作器已就绪|媒体传输结束'
# 应看到 source=environment_defaults 或 source=admin_settings_file、chunk_size_bytes=65536/131072/262144/524288，
# 以及 media_workers 数量；公开频道配置 LOG_CHANNEL_USERNAME 后子 Bot 应在启动时就绪，私有频道则需首次归档更新后出现“媒体工作器已就绪”。
```

若 `PUBLIC_URL` 与实际访问地址不一致，第 4 步会连不上；若索引或会话丢失，令牌会返回 404。

## 相关文档

- 各部署方式：[文档索引](README.md)
- 数据目录说明：[通用准备](README.md#数据目录)
- 反代配置：[反向代理](reverse-proxy.md)