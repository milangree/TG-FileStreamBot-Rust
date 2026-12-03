#!/usr/bin/env bash
set -Eeuo pipefail

if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
  command -v sudo >/dev/null 2>&1 || { echo "部分安装和服务操作需要 root 权限或 sudo。" >&2; exit 1; }
fi

REPOSITORY="${TGFSB_REPOSITORY:-milangree/TG-FileStreamBot-Rust}"
# GHCR 包名与仓库名一致（小写）
IMAGE="${TGFSB_IMAGE:-ghcr.io/${REPOSITORY,,}}"
APP_NAME="tg-filestreambot"
INSTALL_DIR="${TGFSB_INSTALL_DIR:-/opt/tg-filestreambot}"
SERVICE_NAME="tg-filestreambot"
CONFIG_FILE="$INSTALL_DIR/fsb.env"
DATA_DIR="$INSTALL_DIR/data"
COMPOSE_FILE="$INSTALL_DIR/docker-compose.yml"

command -v curl >/dev/null 2>&1 || { echo "需要先安装 curl。" >&2; exit 1; }
command -v tar >/dev/null 2>&1 || { echo "需要先安装 tar。" >&2; exit 1; }

info() { printf '\n==> %s\n' "$*"; }
fail() { printf '错误：%s\n' "$*" >&2; return 1; }
need_root() {
  if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
    fail "请使用 sudo 运行安装脚本。"
  fi
}

fetch() { curl --fail --location --silent --show-error "$@"; }

ensure_config() {
  mkdir -p "$INSTALL_DIR" "$DATA_DIR"
  if [[ ! -f "$CONFIG_FILE" ]]; then
    info "创建配置文件：$CONFIG_FILE"
    fetch "https://raw.githubusercontent.com/$REPOSITORY/main/env.example" > "$CONFIG_FILE"
    chmod 600 "$CONFIG_FILE"
    echo "请先编辑 $CONFIG_FILE，填写 Telegram 凭据、日志频道及 ADMIN_IDS。"
  fi
}

ensure_docker_compose() {
  if docker compose version >/dev/null 2>&1; then return; fi
  fail "未找到 Docker Compose 插件，请先安装 Docker Engine 和 Compose 插件。"
}

install_docker() {
  need_root || return $?
  ensure_docker_compose
  ensure_config
  local port="${HOST_PORT:-8080}"
  if command -v ss >/dev/null 2>&1 && ss -ltn 2>/dev/null | awk 'NR>1{print $4}' | grep -qE "[:.]${port}$"; then
    fail "宿主机端口 ${port} 已被占用：请先停止占用进程（ss -ltnp | grep :${port}），或用 HOST_PORT=<空闲端口> 重新运行。"
  fi
  # 镜像以 UID 10001 运行，绑定目录必须可写，否则 SQLite 会话创建失败。
  chown -R 10001:10001 "$DATA_DIR" 2>/dev/null || true
  cat > "$COMPOSE_FILE" <<EOF
services:
  bot:
    image: ${IMAGE}:latest
    container_name: tg-filestreambot
    restart: unless-stopped
    env_file: fsb.env
    environment:
      HOST: 0.0.0.0
      PORT: 8080
      SESSION_FILE: /data/bot.session
      INDEX_FILE: /data/files.json
      ADMIN_SETTINGS_FILE: /data/admin-settings.json
      AUTH_SETTINGS_FILE: /data/auth.json
    ports:
      - "\${HOST_PORT:-8080}:8080"
    volumes:
      - ./data:/data
EOF
  (cd "$INSTALL_DIR" && docker compose up -d)
  info "云包部署已启动。配置：$CONFIG_FILE"
}

architecture() {
  case "$(uname -m)" in
    x86_64|amd64) echo linux-amd64 ;;
    aarch64|arm64) echo linux-arm64 ;;
    *) fail "暂不支持的 CPU 架构：$(uname -m)" ;;
  esac
}

latest_binary_url() {
  local target="$1" api_url
  api_url="https://api.github.com/repos/$REPOSITORY/releases/latest"
  if command -v jq >/dev/null 2>&1; then
    fetch "$api_url" | jq -r --arg target "$target" '.assets[] | select(.name | contains($target) and endswith(".tar.gz")) | .browser_download_url' | head -n 1
  else
    local tag
    tag="$(curl --fail --location --silent --show-error --output /dev/null --write-out '%{url_effective}' "https://github.com/$REPOSITORY/releases/latest")"
    tag="${tag##*/}"
    printf 'https://github.com/%s/releases/download/%s/%s-%s-%s.tar.gz
' "$REPOSITORY" "$tag" "$APP_NAME" "$tag" "$target"
  fi
}

install_binary() {
  need_root || return $?
  ensure_config
  command -v systemctl >/dev/null 2>&1 || fail "二进制服务安装需要 systemd。"
  local target url staging
  target="$(architecture)"
  url="$(latest_binary_url "$target")"
  [[ -n "$url" && "$url" != null ]] || fail "GitHub Release 中没有找到 $target 二进制包。"
  staging="$(mktemp -d)"
  trap 'rm -rf "$staging"' RETURN
  info "下载 $target 二进制包"
  fetch "$url" -o "$staging/package.tar.gz"
  tar -xzf "$staging/package.tar.gz" -C "$staging"
  install -m 755 "$staging"/*/tg-filestreambot "$INSTALL_DIR/tg-filestreambot"
  cat > /etc/systemd/system/${SERVICE_NAME}.service <<EOF
[Unit]
Description=Telegram 文件流机器人
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$INSTALL_DIR
EnvironmentFile=$CONFIG_FILE
ExecStart=$INSTALL_DIR/tg-filestreambot
Restart=on-failure
RestartSec=5
StateDirectory=tg-filestreambot
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF
  systemctl daemon-reload
  systemctl enable --now "$SERVICE_NAME"
  info "二进制服务已安装并启动。配置：$CONFIG_FILE"
}

select_runtime() {
  if [[ -f "$COMPOSE_FILE" ]]; then echo docker; elif systemctl is-active --quiet "$SERVICE_NAME" 2>/dev/null || systemctl is-enabled --quiet "$SERVICE_NAME" 2>/dev/null; then echo systemd; else echo none; fi
}

service_action() {
  local action="$1" runtime
  runtime="$(select_runtime)"
  case "$runtime:$action" in
    docker:restart) (cd "$INSTALL_DIR" && docker compose restart) ;;
    docker:stop) (cd "$INSTALL_DIR" && docker compose stop) ;;
    docker:start) (cd "$INSTALL_DIR" && docker compose start) ;;
    docker:pause) (cd "$INSTALL_DIR" && docker compose pause) ;;
    docker:resume) (cd "$INSTALL_DIR" && docker compose unpause) ;;
    systemd:restart) systemctl restart "$SERVICE_NAME" ;;
    systemd:stop) systemctl stop "$SERVICE_NAME" ;;
    systemd:start) systemctl start "$SERVICE_NAME" ;;
    systemd:pause) systemctl kill --signal=STOP "$SERVICE_NAME" ;;
    systemd:resume) systemctl kill --signal=CONT "$SERVICE_NAME" ;;
    none:*) fail "尚未安装机器人服务。" ;;
    *) fail "未知运行方式：$runtime" ;;
  esac
  info "操作完成：$action"
}

update_installation() {
  case "$(select_runtime)" in
    docker)
      need_root || return $?
      ensure_docker_compose
      (cd "$INSTALL_DIR" && docker compose pull && docker compose up -d)
      ;;
    systemd)
      need_root || return $?
      local target url staging
      target="$(architecture)"
      url="$(latest_binary_url "$target")"
      staging="$(mktemp -d)"
      trap 'rm -rf "$staging"' RETURN
      fetch "$url" -o "$staging/package.tar.gz"
      tar -xzf "$staging/package.tar.gz" -C "$staging"
      systemctl stop "$SERVICE_NAME"
      install -m 755 "$staging"/*/tg-filestreambot "$INSTALL_DIR/tg-filestreambot.new"
      mv "$INSTALL_DIR/tg-filestreambot.new" "$INSTALL_DIR/tg-filestreambot"
      systemctl start "$SERVICE_NAME"
      ;;
    *) fail "尚未安装机器人服务。" ;;
  esac
  info "已更新到 GitHub 最新版本。"
}

auto_tune() {
  local cpus memory_gib concurrency
  cpus="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)"
  memory_gib=2
  if [[ -r /proc/meminfo ]]; then
    memory_gib="$(awk '/MemTotal:/ {g=int($2/1024/1024); if(g<1) g=1; print g; exit}' /proc/meminfo)"
  fi
  concurrency=$((cpus * 2))
  (( concurrency > 32 )) && concurrency=32
  (( concurrency > memory_gib * 2 )) && concurrency=$((memory_gib * 2))
  (( concurrency < 1 )) && concurrency=1
  ensure_config
  if grep -q '^STREAM_CONCURRENCY=' "$CONFIG_FILE"; then
    sed -i "s/^STREAM_CONCURRENCY=.*/STREAM_CONCURRENCY=$concurrency/" "$CONFIG_FILE"
  else
    printf '\nSTREAM_CONCURRENCY=%s\n' "$concurrency" >> "$CONFIG_FILE"
  fi
  info "已根据 ${cpus} 个 CPU、约 ${memory_gib} GiB 内存设置并发数为 $concurrency；调整在重启后生效。"
}

show_logs() {
  local runtime old_trap
  runtime="$(select_runtime)"
  case "$runtime" in
    docker)
      info "实时日志（Ctrl+C 返回菜单）"
      old_trap="$(trap -p INT || true)"
      trap ':' INT
      (cd "$INSTALL_DIR" && docker compose logs -f --tail=200) || true
      eval "${old_trap:-trap - INT}"
      ;;
    systemd)
      info "实时日志（Ctrl+C 返回菜单）"
      old_trap="$(trap -p INT || true)"
      trap ':' INT
      journalctl -u "$SERVICE_NAME" -f -n 200 --no-pager || true
      eval "${old_trap:-trap - INT}"
      ;;
    *) fail "尚未安装机器人服务，无法查看日志。" ;;
  esac
}

edit_config() {
  need_root || return $?
  ensure_config
  local editor_cmd="${EDITOR:-}"
  if [[ -z "$editor_cmd" ]]; then
    if command -v nano >/dev/null 2>&1; then
      editor_cmd=nano
    elif command -v vi >/dev/null 2>&1; then
      editor_cmd=vi
    else
      fail "未找到 nano/vi，请设置 EDITOR 环境变量后重试。"
      return 1
    fi
  fi
  "$editor_cmd" "$CONFIG_FILE"
  chmod 600 "$CONFIG_FILE"
  info "配置已保存：$CONFIG_FILE"
  local answer
  read -r -p "是否立即重启使配置生效？[y/N] " answer
  if [[ "$answer" =~ ^[Yy]$ ]]; then
    service_action restart
  else
    echo "稍后可在菜单选择“重启服务”（3）使配置生效。"
  fi
}

uninstall() {
  need_root || return $?
  local runtime
  runtime="$(select_runtime)"
  if [[ "$runtime" == docker ]]; then
    (cd "$INSTALL_DIR" && docker compose down)
  elif [[ "$runtime" == systemd ]]; then
    systemctl disable --now "$SERVICE_NAME" || true
    rm -f "/etc/systemd/system/${SERVICE_NAME}.service"
    systemctl daemon-reload
  fi
  if [[ -d "$INSTALL_DIR" ]]; then
    read -r -p "保留配置和数据 $DATA_DIR？[Y/n] " keep_data
    if [[ "$keep_data" =~ ^[Nn]$ ]]; then rm -rf "$INSTALL_DIR"; else rm -f "$INSTALL_DIR/tg-filestreambot" "$COMPOSE_FILE"; fi
  fi
  info "已卸载机器人服务。"
}

menu() {
  while true; do
    cat <<'EOF'

TG-FileStreamBot 安装与运维
  1) 云包部署（GHCR 镜像，Docker Compose）
  2) Linux 二进制 + systemd 安装/启动
  3) 重启服务
  4) 暂停服务
  5) 恢复服务
  6) 停止服务
  7) 启动服务
  8) 更新到 GitHub 最新版本
  9) 查看实时日志
 10) 修改配置
 11) 根据设备配置自动调优
 12) 卸载服务
  0) 退出
EOF
    read -r -p "请选择操作 [0-12]：" choice
    case "$choice" in
      1) install_docker ;;
      2) install_binary ;;
      3) service_action restart ;;
      4) service_action pause ;;
      5) service_action resume ;;
      6) service_action stop ;;
      7) service_action start ;;
      8) update_installation ;;
      9) show_logs ;;
     10) edit_config ;;
     11) auto_tune ;;
     12) uninstall ;;
      0) exit 0 ;;
      *) echo "选项无效，请重试。" ;;
    esac
  done
}

if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
  exec sudo -E bash "$0" "$@"
fi
menu "$@"
