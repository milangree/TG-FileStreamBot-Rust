# 方式八：容器平台与云托管

适用于 Render、Railway、Fly.io、Kubernetes 等托管环境。平台差异较大，这里只列与程序行为相关的硬性要求。前置凭据见[通用准备](README.md#通用准备)。

## 必须满足

1. **持久卷**：把平台持久磁盘挂到 `/app/data`，保证容器用户 UID `10001` 可写；否则每次重启都会丢失 `bot.session` 与 `files.json`，需要重新登录且旧链接失效。
2. **单副本**：副本数固定为 1，不要开启多副本或多实例滚动。多实例会导致 `getUpdates` 409。
3. **端口**：容器监听 `PORT`（默认 8080）。平台若注入 `PORT` 则无需额外设置；否则显式设置 `PORT=8080` 并把服务端口指向 8080。
4. **PUBLIC_URL**：设为平台分配的公网域名（含 `https://`，不带结尾斜杠），否则机器人回复的链接指向 localhost。
5. **常驻进程**：不要使用只响应 HTTP 请求的 Serverless 模式，本程序需要长期运行并轮询 Telegram。

## Kubernetes 要点

- `Deployment` 设置 `replicas: 1`，且 `strategy.type: Recreate`，避免新旧 Pod 同时轮询。
- 挂载 PVC 到 `/app/data`，设置 `securityContext.runAsUser: 10001`、`fsGroup: 10001` 以获得写权限。
- 探针使用 `GET /health`。
- 环境变量通过 `Secret` 注入；`API_HASH`、`BOT_TOKEN` 不要写进 ConfigMap。

## 平台与架构支持

| 平台 | 支持情况 | 说明 |
|---|---|---|
| Linux x86_64 | 官方二进制 / 云包 | glibc 2.39+（二进制在 Ubuntu 24.04 构建；旧系统用云包镜像或本地编译） |
| Linux arm64 | 官方二进制 / 云包 | 同上 |
| macOS | 仅容器 | 没有 darwin 发行包；可用 Docker Desktop 或自行编译 |
| Windows | 仅容器 | 没有原生 Windows 构建；使用 Docker Desktop（WSL2 后端） |

Windows/WSL2 提示：

- 在 WSL2 内启用 systemd（`/etc/wsl.conf` 中 `[boot] systemd=true`）后，可按[源码 + systemd](deploy-systemd.md)安装为服务。
- 使用 Docker Desktop 时，`PUBLIC_URL` 应填 Windows 主机可达的地址。

## 相关文档

- 云包与单容器：[Docker 部署](deploy-docker.md)
- 平台健康检查与应用验收：[部署验收](operations.md#部署验收)
- 探活失败排查：[故障排查](troubleshooting.md)