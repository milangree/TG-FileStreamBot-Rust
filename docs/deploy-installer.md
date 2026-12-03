# 方式四：install.sh 一键安装与运维

`install.sh` 把安装、服务管理和调优收敛到一个中文菜单，支持云包（Docker Compose）与 systemd 两种运行方式。前置凭据见[通用准备](README.md#通用准备)。

## 下载并运行

```sh
curl -fsSL https://raw.githubusercontent.com/milangree/TG-FileStreamBot-Rust/main/install.sh -o install.sh
chmod +x install.sh
sudo ./install.sh
```

需要 `curl`、`tar`；二进制模式还需要 systemd，Docker 模式需要 Docker Engine 与 Compose 插件。脚本检测到非 root 时会自动用 `sudo` 重新执行。

## 菜单项

| 选项 | 行为 |
|---|---|
| 1 | 云包部署：写入 `/opt/tg-filestreambot/docker-compose.yml`，引用 `ghcr.io/milangree/tg-filestreambot-rust:latest` 与 `./data` 绑定目录，随后 `docker compose up -d` |
| 2 | 下载与当前架构匹配的最新 Release 二进制，安装到 `/opt/tg-filestreambot/tg-filestreambot`，写入并启动 systemd 服务 |
| 3 | 重启（`compose restart` / `systemctl restart`） |
| 4 | 暂停（`compose pause` / `SIGSTOP`） |
| 5 | 恢复（`compose unpause` / `SIGCONT`） |
| 6 | 停止（`compose stop` / `systemctl stop`） |
| 7 | 启动（`compose start` / `systemctl start`） |
| 8 | 更新：Docker 模式 `compose pull && up -d`；systemd 模式下载最新二进制并替换 |
| 9 | 查看实时日志：Docker 模式 `docker compose logs -f --tail=200`，systemd 模式 `journalctl -u tg-filestreambot -f -n 200`；按 Ctrl+C 返回菜单 |
| 10 | 修改配置：用 `$EDITOR`（未设置时回退 `nano`/`vi`）打开 `/opt/tg-filestreambot/fsb.env`，保存后询问是否立即重启 |
| 11 | 按 CPU 与内存写入 `STREAM_CONCURRENCY`（`CPU 核数 × 2`，上限 32，再受内存 GiB × 2 限制），重启后生效 |
| 12 | 卸载：停止并移除服务或 compose，随后询问是否保留配置与 `data/` |

## 首次安装后的必做步骤

1. 编辑 `/opt/tg-filestreambot/fsb.env`，填写 `API_ID`、`API_HASH`、`BOT_TOKEN`、`LOG_CHANNEL`、`PUBLIC_URL`、`ADMIN_IDS`。
2. 选择 3（重启）或先 6 再 7，让新配置生效。
3. 若 Docker 模式拉取镜像失败，说明云包仍是私有：在云包页面改为 Public，或执行

   ```sh
   echo "$GITHUB_TOKEN" | docker login ghcr.io -u <用户名> --password-stdin
   ```

   令牌需要 `read:packages` 权限。

## 可变环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `TGFSB_REPOSITORY` | `milangree/TG-FileStreamBot-Rust` | 下载源码模板与 Release 的仓库，使用自己的 fork 时覆盖 |
| `TGFSB_IMAGE` | `ghcr.io/milangree/tg-filestreambot-rust` | 云包镜像地址，使用自己的镜像时覆盖 |
| `TGFSB_INSTALL_DIR` | `/opt/tg-filestreambot` | 安装目录 |
| `HOST_PORT` | `8080` | Docker 模式映射到宿主机的端口 |

Docker 模式下 `./data` 绑定到容器 `/app/data`，镜像以 UID `10001` 运行；脚本会自动把该目录授权给 `10001`。手工编写 compose 时请自行执行 `sudo chown -R 10001:10001 ./data`。

## 相关文档

- 手工云包部署：[Docker 部署](deploy-docker.md)
- 手工二进制部署：[预编译二进制 + systemd](deploy-binary.md)
- 卸载与备份：[运维](operations.md)