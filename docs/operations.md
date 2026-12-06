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

管理面板的运行策略会立即生效，包括链接令牌初始长度；令牌长度只影响之后新归档的文件，已有链接保持不变。动态添加的分流 Bot token 保存在 `ADMIN_SETTINGS_FILE`；备份该文件时按凭据保护，面板状态和日志会隐藏令牌。目标群组/频道的接入流程需要具备管理权限的用户实际邀请分流 Bot 加入；主 Bot 需有权限创建邀请链接并提升成员。工作器健康状态每 30 秒检查；更新流断开、频道引用缺失或 MTProto 读取连续失败时会标为不可用。传输达到重试上限后会切换其他可用工作器，并从当前 Range 偏移续传。可通过健康检查从冷却状态恢复的工作器会重新加入池；更新流退出的工作器保持停用，需重启服务恢复。监听地址、公开 URL、Bot 身份与令牌、归档频道、数据路径、管理员 ID 和签名密钥属于部署配置，修改后需要重启。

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

# 3. 私聊发送视频，应收到“在线播放”“下载”按钮；在线播放打开轻量 HTML5 播放器页
# 非视频文件只显示下载按钮；播放器使用现有 /stream Range 接口，旧直链仍兼容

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

# 7. Prometheus 指标、播放器与工作器诊断
curl -fsS http://127.0.0.1:8080/metrics | grep tg_filestream_
curl -fsS "https://files.example.com/player/<视频令牌>" | grep -E '<video|controls'
curl -sD - -o /dev/null -r 0-1023 "https://files.example.com/download/<令牌>"
# Range响应应包含 X-TGFS-Range、X-TGFS-Backend、X-TGFS-Chunk-Size；指标不包含token、文件名或用户ID
# 管理面板的“分流 Bot”页显示最后健康状态；服务每30秒探测，失败传输切换工作器并从当前Range偏移续传
```

## 链接撤销与访问记录

管理员在私聊的「链接审计」面板输入文件 token，即可查看有效、已撤销或已过期状态，以及最近访问时间、请求次数、计入字节数和状态码摘要。撤销后 `/stream` 与 `/download` 返回 `410 Gone`；恢复只解除撤销，已过期文件仍不可访问。访问摘要在请求路径内存更新，每 30 秒写回索引，服务优雅退出时再执行一次最终刷新。旧索引缺少 `revoked_at` 与访问摘要字段时会按未撤销、空摘要兼容读取。

访问字节数按响应请求的完整长度或单段 Range 长度累计，HEAD、错误和限流响应计入请求次数与状态码但不计字节。摘要只保存文件级聚合值，不记录访问者 token、IP 或完整 URL；备份 `files.json` 时应与其他运行时数据一起保护。

## 临时链接、配额与自动清理

启用 `LINK_SIGNING_SECRET` 后，机器人发送的链接会附加 `expires` 与 `sig` 参数；签名使用 HMAC-SHA256，默认 24 小时有效。设置 `LINK_SIGNING_BIND_USER=true` 时还会附加 `uid`，服务端会校验链接与用户绑定。迁移期间可保持 `ALLOW_LEGACY_LINKS=true`，确认新链接正常后再关闭旧链接。

`PER_USER_STREAM_LIMIT`、`PER_USER_UPLOAD_LIMIT`、`DAILY_UPLOAD_COUNT_LIMIT` 和 `DAILY_UPLOAD_BYTES_LIMIT` 均按 Telegram 用户独立统计，`0` 表示不限；超限的 HTTP 流请求返回 `429`，上传会在 Bot 中提示具体配额。每日统计按 UTC 日期滚动，上传失败会回滚预留额度。

设置 `FILE_EXPIRY_SEC` 后，新索引条目会在对应秒数后过期；`0` 表示永久。显式设置过期时间的索引条目会在启动时和后台周期任务中清理；旧索引缺少 `expires_at` 的条目视为永久保留。如果归档频道不允许机器人删除消息，消息可能残留在频道中，但链接与索引仍会按期失效。

若 `PUBLIC_URL` 与实际访问地址不一致，第 4 步会连不上；若索引或会话丢失，令牌会返回 404。

## 相关文档

- 各部署方式：[文档索引](README.md)
- 数据目录说明：[通用准备](README.md#数据目录)
- 反代配置：[反向代理](reverse-proxy.md)