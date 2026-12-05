# AGENTS.md

本文件是面向 Codex、Cursor、Claude Code、Copilot 等编码代理的仓库操作手册。规则以仓库当前实现、`Cargo.toml`、README、部署文档和 GitHub Actions 为准；若代码与文档冲突，先以运行时行为和 CI 配置为准，再同步修正文档。

## 项目概览

- TG-FileStreamBot 的 Rust 重写版：Telegram Bot API 长轮询接收私聊文件，归档到频道，并提供可续传的在线播放/下载链接。
- 技术栈：Rust 2024 edition、Tokio、Axum 0.8、Grammers 0.12（MTProto）、Reqwest 0.12、Serde/JSON、SQLite 会话、Tracing。
- `Cargo.toml` 要求 Rust `1.89` 或更新版本，包名为 `tg-filestreambot-rs`，可执行文件为 `tg-filestreambot`。
- 许可证：AGPL-3.0-or-later。不要把凭据、运行时会话或用户数据加入版本库。

## 环境与安装

### 本地 Rust 开发

Debian/Ubuntu 的源码构建依赖以 `docs/deploy-local.md` 和 CI 为准：

```sh
sudo apt-get update
sudo apt-get install -y build-essential clang libclang-dev cmake pkg-config libsqlite3-dev git
```

安装 Rust 1.89+ 后，在仓库根目录执行：

```sh
cargo build --locked --release
```

`Cargo.lock` 是提交的锁文件。新增或升级依赖后必须审阅锁文件变更，并用 `--locked` 验证，避免本地隐式更新依赖。

### 配置与运行时数据

1. 复制模板：`cp env.example fsb.env`。
2. 至少填写 `API_ID`、`API_HASH`、`BOT_TOKEN`、`LOG_CHANNEL`；公网部署还要把 `PUBLIC_URL` 改成实际可访问的地址。
3. 需要导出配置时使用：

   ```sh
   set -a
   . ./fsb.env
   set +a
   ```

   程序也会通过 `dotenvy` 尝试读取当前目录的 `.env`。
4. `fsb.env`、`.env`、Telegram token/API hash、SQLite 会话都属于敏感数据。不要在日志、测试输出、提交或 PR 中暴露它们。

默认运行时文件位于 `data/`：

- `SESSION_FILE`：主 Bot 的 Grammers SQLite 会话；子 Bot 会在同一基础路径后追加 `.worker-<token-hash>`。
- `INDEX_FILE`：文件 token 到 Telegram 消息/文件元数据的 JSON 索引。
- `ADMIN_SETTINGS_FILE`：管理员面板设置 JSON；存在时优先于 `STREAM_*` 环境默认值。
- `AUTH_SETTINGS_FILE`：用户授权和白名单模式 JSON。

这些文件必须持久化；删除或更换路径会使旧会话失效、旧链接返回 404。容器部署时将它们放在 `/app/data` 持久卷或可写绑定目录中。

## 常用命令

以下命令均在仓库根目录执行。

### 开发、格式化、测试、构建

```sh
# 开发运行（需要已配置 fsb.env 或导出的环境变量）
cargo run --release

# 检查格式；与 CI 完全一致
cargo fmt --all -- --check

# 按仓库格式化（会修改 Rust 源文件）
cargo fmt --all

# 运行锁定依赖下的单元测试
cargo test --locked

# 生产构建；产物为 target/release/tg-filestreambot
cargo build --locked --release
```

仓库当前没有 Makefile、`rust-toolchain.toml`、Clippy 配置或独立的 lint/typecheck 脚本；不要把未在仓库或 CI 中确认的命令写成强制检查。GitHub Actions（`.github/workflows/ci.yml`）实际执行 `cargo fmt --all -- --check`、`cargo test --locked` 和 `cargo build --locked --release`。

### Docker

默认 Compose 使用 GHCR 镜像，不需要本地编译：

```sh
docker compose pull
docker compose up -d
docker compose logs -f
```

修改源码后叠加本地构建覆盖文件：

```sh
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
docker compose logs -f
```

容器内端口固定为 `8080`，只通过 `HOST_PORT` 修改宿主机映射，例如 `HOST_PORT=8081 docker compose up -d`；不要为了修改宿主机端口改掉容器内 `PORT`。`docker compose down -v` 会删除命名卷并使旧链接/会话失效，执行前必须明确确认。

### 运行验收

服务启动后，健康检查应返回 `ok`：

```sh
curl -fsS http://127.0.0.1:8080/health
```

公网或反代部署可按 `docs/operations.md` 验收 `HEAD`、单段 `Range` 请求（成功时 `206`）和实际下载链接。需要 Telegram 凭据的端到端验证只能在已配置的运行环境中执行，不要为测试提交真实配置。

## 架构与仓库地图

入口与调用链：`src/main.rs` 读取配置、创建 MTProto 会话和状态，启动 Bot API 长轮询与 Axum HTTP 服务；收到文件后由 `src/bot.rs` 归档并写索引；HTTP 请求由 `src/streaming.rs` 读取索引并从 Bot API/MTProto 流式返回。

- `src/main.rs`：程序启动、日志初始化、配置/会话/状态组装、优雅关闭（SIGINT/SIGTERM）。`AppState` 在各模块间共享。
- `src/config.rs`：环境变量解析、默认值、范围校验、Telegram ID 列表和公网 URL 判断。新增配置时同时更新 `env.example`、README 和部署文档。
- `src/bot.rs`：Bot API `getUpdates` 长轮询、四个文本命令（`/start`、`/help`、`/info`、`/admin`）、按钮回调、权限检查、文件类型开关、去重、`copyMessage` 归档和链接回复。
- `src/auth.rs`：授权/限时授权/白名单状态及用户资料的 JSON 持久化；管理员始终拥有授权。
- `src/admin.rs`：暂停/接收/在线播放/下载开关、并发/超时/重试/分片大小、文件类型设置及管理员面板 JSON 持久化。
- `src/store.rs`：`FileEntry` 和 `FileIndex`，token 查找、去重、分配、原子 JSON 写入；`make_hash` 生成文件 token 基础 hash。
- `src/backup.rs`：清理 `<name>.bak.*` 历史备份，保留最近 3 份。
- `src/download_bots.rs`：主 Bot 和可选子 Bot 的 MTProto worker 池、Bot 身份校验、频道引用/access_hash 缓存、并发租约和源消息选择。
- `src/streaming.rs`：`/health`、`/stream/{token}`、`/download/{token}`（含旧的 filename 路径）、GET/HEAD、单段 HTTP Range、Bot API 小文件回退、MTProto 分片下载、重试和失败通知。
- `Cargo.toml` / `Cargo.lock`：包元数据、Rust 版本、依赖和锁定版本。
- `Dockerfile`：`rust:1.89-bookworm` 构建阶段及 `debian:bookworm-slim` 运行阶段；容器以 UID `10001` 运行，依赖 clang/cmake/libsqlite3。
- `docker-compose.yml` / `docker-compose.build.yml`：GHCR 默认镜像和本地构建覆盖。
- `env.example`：不含真实密钥的配置模板。
- `install.sh`：交互式 Docker/systemd 安装、重启、更新、日志、自动调优和卸载脚本。
- `docs/`：部署、反向代理、运维、验收和故障排查说明；`docs/README.md` 是入口。
- `.github/workflows/ci.yml`：main/master 推送和 PR 的格式、测试、release 构建检查。仅 README/docs 变更不会触发该 CI 工作流。
- `.github/workflows/release.yml`：`v*` 标签触发 Linux amd64/arm64 二进制打包、GitHub Release 和多架构 GHCR 镜像发布。

## 代码规范

- 以 `cargo fmt` 的输出为唯一 Rust 格式基准；保持 Rust 2024 语法和现有导入分组风格。模块按职责拆分，默认保持函数/类型私有，只有跨模块 API 才使用 `pub`。
- 异步 I/O 使用 Tokio；不要在异步路径引入阻塞文件/网络操作。共享状态沿用 `Arc`、`RwLock`、`Mutex` 和原子类型的现有模式，缩短锁的持有时间，尤其不要在下载期间持有全局选择锁。
- 可恢复错误使用 `anyhow::Result`、`Context`、`ensure!`/`bail!`，错误信息要说明操作和路径/ID。用户可见文本和运维日志保持中文；日志使用 `tracing` 的结构化字段，不要拼接 token/API hash。
- 配置和持久化结构沿用 `serde` 派生。JSON 更新采用“写 `.json.tmp` 后 `rename`”的原子替换方式；涉及 `data/` 的变更要考虑进程中断和旧文件兼容。
- 单元测试与实现放在对应文件的 `#[cfg(test)] mod tests` 中；已有测试使用 `#[test]` 或 `#[tokio::test]`，临时文件名带进程/时间信息并在结束时清理。新增解析、范围、授权、持久化和路由行为时优先补测试。
- 机器人界面当前只保留四个文本命令，其余操作走按钮；现有界面和链接输出不使用表情符号。不要未经需求改变按钮 action 字符串、环境变量名、HTTP 路径或 JSON 字段名。

## 关键行为约束

- 同一时间只能运行一个实例；Bot API `getUpdates` 多实例会产生 `409 Conflict`。
- 主 Bot 独占 Bot API 更新处理和文件归档；`DOWNLOAD_BOT_TOKENS` 子 Bot 只承接下载/在线播放/预览媒体，不处理命令、索引或归档。
- 新文件索引同时记录发送者私聊源消息和归档频道消息。流式读取优先走 Bot API（索引有 `file_id` 且文件不超过 20 MiB），否则使用可用 MTProto worker 和分片下载；修改来源选择或兼容旧索引时必须保留回退与自动修复逻辑。
- `/stream` 默认 `inline`，`/download` 默认 `attachment`；必须保留 GET/HEAD、`Accept-Ranges`、单段 Range 的 `206`/无效范围 `416` 语义和 `Content-Disposition` 的 ASCII 回退 + UTF-8 文件名。
- `STREAM_CHUNK_SIZE_BYTES` 必须在 4096–524288 字节且为 4096 的整数倍；管理员按钮的标准档位是 64/128/256/512 KiB。并发、超时和重试设置会同时影响运行时行为与日志核验。
- `PUBLIC_URL` 只用于生成用户链接；HTTP 服务监听由 `HOST`/`PORT` 控制。默认 `localhost` 链接只能本机访问，公网部署必须通过反向代理或直接暴露正确地址。

## 边界与禁止事项

- 不要提交或覆盖 `/target/`、`/data/`、`/fsb.env`、`/.env`（均已列入 `.gitignore`），也不要把 `bot.session*`、`files.json`、`auth.json`、管理员设置或备份文件加入提交。
- 不要在未明确确认时执行 `docker compose down -v`、删除 `data/`/命名卷、清空索引、删除 SQLite 会话或运行安装脚本的卸载分支；这些操作会使旧链接或登录状态失效。
- 不要把真实 Telegram 凭据写入示例、测试、日志、issue 或 PR。需要演示时使用占位值并在输出中打码。
- 改动依赖、Rust 版本、Docker 基础镜像、HTTP 协议、持久化 schema 或环境变量时，必须同时检查对应文档、迁移兼容性和 release/CI 工作流；不要只改单个文件。
- 不要为“顺手清理”重排无关代码、批量改用户界面文字或删除看似陈旧的兼容路径；先确认调用链和已有索引/部署兼容需求。

## Git、提交与变更约束

- 最近提交使用简短的 Conventional Commit 风格前缀，例如 `feat: ...`、`fix: ...`、`chore: ...`；版本提交沿用 `chore: 版本升至 ...`。保持同一风格，主题说明具体行为，不在一次提交混入无关重构。
- 仓库未发现单独的分支命名规范、PR 模板或贡献指南；不要虚构强制流程。若协作平台有额外要求，按目标项目/组织要求补充。
- 涉及用户可见行为、环境变量、部署方式或 release 行为的改动，应在同一变更中更新对应 README/docs，并说明迁移或回滚影响。
- 不要修改 `.github/workflows/release.yml` 来绕过构建检查，也不要手工提交 `target/` 或发布压缩包。版本发布使用 `v*` 标签，由现有 Release workflow 生成二进制、校验和、GitHub Release 和多架构镜像。

## 编码代理工作流程

1. 先执行 `git status --short --branch`，确认用户已有改动；只修改任务相关文件，不覆盖或回滚未由本次代理创建的改动。
2. 阅读相关模块、`Cargo.toml`、`env.example`、README/部署文档和 CI；沿调用链确认影响范围，再开始编辑。
3. 小步修改并保持持久化格式、环境变量、路径、按钮 action 和 HTTP 兼容；新增行为优先在相应 `#[cfg(test)]` 模块补测试。
4. 按顺序执行：
   1. `cargo fmt --all -- --check`
   2. `cargo test --locked`
   3. `cargo build --locked --release`
   4. 若涉及运行时/路由，使用已配置环境启动后执行 `curl -fsS http://127.0.0.1:8080/health`，并按需验证 HEAD/Range。
5. 查看 `git diff --check`、`git diff` 和 `git status --short`；确认没有凭据、运行时数据、临时文件或非任务产物。
6. 汇报测试命令及结果、未执行的环境依赖验证、配置/迁移注意事项；不要声称执行了需要 Telegram 凭据或外部服务的步骤。

## 交付前清单

- [ ] 代码通过 `cargo fmt --all -- --check`。
- [ ] `cargo test --locked` 通过，新增行为有覆盖。
- [ ] `cargo build --locked --release` 通过（若依赖/平台相关失败，记录原始错误）。
- [ ] 相关环境模板、README/docs、Docker 或 CI 文件已同步（若行为有变化）。
- [ ] 持久化文件兼容、旧链接/会话策略和回滚方式已检查。
- [ ] `git diff` 只包含任务相关文件；没有 `target/`、`data/`、凭据、会话、日志或构建压缩包。
- [ ] 提交信息遵循仓库已有 `feat:`/`fix:`/`chore:` 前缀；未获明确要求时不创建 commit、tag 或 push。
