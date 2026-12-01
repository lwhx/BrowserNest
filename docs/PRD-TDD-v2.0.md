# BrowserNest V2.0 开发文档（PRD + TDD：单开精简 + 本地 AI 受控 CDP 版）

> 本文保留 V2.0 的单开阶段设计。当前支持多个 Brave 环境并行运行、各自分配回环 CDP 端口，环境表单使用账号标签和备注。当前操作、存储布局与构建命令见 [README](../README.md)。

> 版本：V2.0（面向少量自媒体账号单开管理 + 本地 AI 受控操作；替代重型多开版 V1.2）
> 平台：Windows 10/11 x64
> 浏览器：本机官方 Brave 稳定版
> 目标：一个轻量桌面管理器，在非 C 盘持久化保存少量独立 Brave 账号环境，并通过受控本地 CDP 让本地 AI（如 Chrome DevTools MCP）打开即可接管页面协助发布小红书、视频号等内容。

## 1. 产品范围与定位调整

### 1.1 相比 V1.2 的核心取舍

- **保留的底线**：非 C 盘独立 `user-data-dir` 隔离、本机官方 Brave 稳定版（自带完整 H.264/MP4 编解码器与正常浏览器环境）、真实进程/窗口核验、安全删除进本地回收目录、单实例核心 + 同用户 Named Pipe + 控制台 CLI。
- **核心新增**：单开互斥切号机制、仅绑定 `127.0.0.1` 的受控本地 CDP 端口、CDP 就绪探活并返回连接信息给 AI、支持每个环境预设创作者后台入口 URL、原生 Profile 名称/颜色区分、重要账号防误删锁定、优雅关闭窗口（`WM_CLOSE`）。
- **主动砍掉（降低 60% 开发与维护成本）**：
  - 取消多开并发调度与多环境同时运行管理（当前账号少、不需要多开发布，单开最稳且无端口冲突）。
  - 取消独立双根目录（合并为单一非 C 盘 `data_root`）及复杂离线迁移辅助程序 `migration-helper`（换盘需求改为停机后手动移动目录 + 设置页“重新定位已有目录”）。

### 1.2 必须实现（P0）

| 编号 | 功能 | 验收要求 |
|---|---|---|
| F01 | 桌面环境列表 | 展示名称、UUID（可复制）、标签/颜色、默认入口 URL、真实运行状态、锁定状态；支持搜索与改名 |
| F02 | 新建环境 | 填写名称（可选预设入口 URL 与主题色）；生成 UUID v4 与独立非 C 盘 `user-data-dir` 及 `downloads` |
| F03 | 单开启动与切号保护 | 同一时间最多运行一个受管环境；打开新环境前若已有其他受管环境在运行，提示先关闭（支持优雅关闭 `WM_CLOSE`）；重复打开当前环境则复用并前置窗口 |
| F04 | 受控本地 CDP 模式 | 启动受管 Brave 时仅在 `127.0.0.1:<port>` 开启远程调试（默认 `9222`），探活确认就绪后暴露 `cdp_url` / `ws_endpoint` 给本地 AI 接管操作 |
| F05 | 删除与防误删 | 已停止且未锁定时经 GUI 确认安全移入同卷 `trash\<uuid>`；禁止 AI 删除或永久清空 |
| F06 | 非 C 盘单一数据根 | 首次启动前通过原生对话框选择非 C 盘固定 NTFS 目录 `data_root`；全部受控数据（DB/WebView2/日志/Profiles/下载/回收）落在该目录，绝不回退 C 盘；支持设置页重新定位已有数据目录 |
| F07 | Brave 检测与配置 | 自动检测本机官方 Brave 稳定版路径与版本，支持手动浏览选择与配置默认 CDP 端口 |
| F08 | AI CLI 契约 | `browsernest-cli.exe` 输出稳定 UTF-8 JSON，支持 `list`、`resolve`、`status`、`open`（返回 CDP 连接信息）、`close`（优雅关闭以便切号） |

### 1.3 明确不做的功能

不开发魔改内核、设备指纹伪装、代理切换、自动绕过验证码/CAPTCHA、自动破解登录、Cookie 导出、公网暴露 CDP（严禁绑定 `0.0.0.0`）、云同步、多开并发发布、后台定时无人值守群发。

> **人机协作红线**：扫码登录、滑块/短信验证码必须由人工在可见 Brave 窗口中完成；AI 协助完成素材上传与文案填写后，默认停在草稿/待确认页由人工确认发布。

## 2. 技术架构

| 模块 | 技术选型 |
|---|---|
| 桌面 UI | Tauri 2 + Vue 3 + TypeScript + Naive UI |
| 核心引擎 | Rust（单实例核心） |
| 本地数据库 | SQLite（`rusqlite` + `bundled`，WAL + `temp_store = MEMORY`） |
| Windows 进程与窗口 | `windows` crate / Win32 API（PEB 命令行读取、`EnumWindows`、`WM_CLOSE`） |
| CLI | Rust + `clap`，独立控制台程序 `browsernest-cli.exe` |
| 本地 IPC | Windows Named Pipe（限当前用户与交互会话） |
| AI 页面控制接入 | 本地 **Chrome DevTools MCP** / Playwright MCP 直连核心返回的 `http://127.0.0.1:<port>` |

```mermaid
flowchart TD
  UI[BrowserNest 桌面界面] -->|Tauri IPC| Core[单实例 Rust 核心]
  AI[本地 AI / Antigravity / Agent] -->|1. 查号 / 开浏览器 / 切号| CLI[browsernest-cli.exe]
  CLI -->|当前用户 Named Pipe| Core
  Core --> DB[(SQLite)]
  Core --> PM[单开 Brave 进程与端口管理]
  PM -->|独立 user-data-dir + 127.0.0.1:9222| Brave[本机官方 Brave 稳定版]
  AI -->|2. Chrome DevTools MCP / CDP| Brave
```

**单实例规则**：同一 Windows 用户同一交互会话只运行一个核心。若此前已由 CLI 拉起 `browsernest.exe --background`（不初始化 WebView2），用户随后双击启动 GUI 时，新 GUI 通过 Named Pipe 发送内部指令 `ui.activate` 唤醒既有核心创建/前置主窗口，自身退出。不同会话冲突时返回明确错误。

## 3. 桌面交互设计

- **首次启动**：在初始化 SQLite、日志、WebView2 之前，弹出 Windows 原生目录选择对话框，让用户选择非 C 盘本地固定 NTFS 目录作为 `data_root`（如 `D:\BrowserNestData`），也支持“关联已有 BrowserNest 数据目录”。取消则安全退出，不在 C 盘写业务数据。
- **主界面（账号列表）**：
  - 顶部：搜索框（名称/UUID）、当前活跃环境与 CDP 状态指示条（如 `运行中：小红书主号 · CDP 127.0.0.1:9222` + 一键优雅关闭按钮）、新建环境、设置。
  - 列表列：主题色点 + 名称、平台/备注或默认入口 URL 简示、UUID（可一键复制）、真实状态（`stopped` / `starting` / `running` / `background` / `unknown` / `error`）、操作（打开/前置、优雅关闭、改名、锁定开关、打开下载目录、删除）。
- **新建/编辑弹窗**：名称（必填）、可选默认打开网址（仅允许 `https://`，如 `https://creator.xiaohongshu.com`、`https://channels.weixin.qq.com`）、主题色、锁定防误删开关。
- **单开切号提示**：当前已有环境 A 运行时点击打开环境 B，弹窗提示“当前正在运行【环境 A】，请先关闭后再切换”，提供「优雅关闭 A 并打开 B」或「取消」。
- **设置页**：
  - Brave 路径检测结果、版本号、手动浏览按钮。
  - 本地 CDP 端口设置（默认 `9222`，限定 `1024–65535`，仅绑定 `127.0.0.1`）。
  - 当前 `data_root` 路径、剩余空间、「打开数据目录」「打开回收目录」「重新定位已有目录」（停机后人工搬移目录到新盘时用于重新绑定）。

## 4. 非 C 盘存储与路径安全（P0）

### 4.1 目录布局（单一 `data_root`）

```text
D:\BrowserNestData\                        # data_root（非 C 盘本地固定 NTFS）
├── .browsernest-root.json                 # 根目录身份标识（installation_id / schema_version）
├── browsernest.sqlite3
├── browsernest.sqlite3-wal
├── browsernest.sqlite3-shm
├── logs\
├── webview2\                              # Tauri WebView2 专用数据目录
├── temp\                                  # 应用可控临时文件
├── profiles\
│   └── <uuid>\
│       ├── user-data\                     # Brave --user-data-dir（含 Default\Preferences）
│       └── downloads\                     # 该账号专属默认下载目录
└── trash\
    └── <uuid>\                            # 删除移入的本地回收目录
```

### 4.2 定位与路径不变量

1. **统一注册表定位**：仅在 `HKCU\Software\BrowserNest` 下写单一 `StorageLocator` JSON（包含 `schema_version`、`installation_id`、`data_root` 绝对路径、Volume GUID `\\?\Volume{...}\` + `VolumeSerialNumber`）。GUI 与 CLI 严格共用该定位；未配置返回 `SETUP_REQUIRED`，磁盘丢失/卷不匹配报错拒绝，绝不自动在 C 盘建空库兜底。
2. **卷与路径安全**：
   - `data_root` 必须位于非 C 盘、非 Windows 系统卷的本地固定 NTFS 盘（`GetDriveTypeW == DRIVE_FIXED` 且文件系统为 `NTFS`），禁止盘根目录、Windows 目录、程序安装目录、UNC 网络盘及非专用非空目录。
   - 区分用户输入层与内部 I/O 层：用户输入层拒绝相对路径、路径穿越、reparse point（符号链接/联接）及 `\\.\` / `\??\` / `\\?\` 原始前缀；验证通过后的内部文件操作及 Manifest 启用 `longPathAware` 与 `\\?\` 扩展路径，避免 Chromium 深层文件触发 260 字符 `MAX_PATH` 失败。
3. **WebView2 与 SQLite 隔离**：`tauri.conf.json` 配置 `app.windows = []` 禁止自动创建窗口，在验证 `data_root` 后用 `WebviewWindowBuilder::data_directory(<data_root>\webview2)` 动态建窗；SQLite 固定 `PRAGMA temp_store = MEMORY`。
4. **名称与配置预置**：
   - 名称去除首尾空白后限 1–80 个 Unicode 标量值，禁止控制字符与零宽字符，常规中文、英文、数字、空格与标点均允许；以 NFKC + 小写生成的 `name_key` 在非删除记录中唯一。
   - 仅在新建环境时，向 `<uuid>\user-data\Default\Preferences` 预置默认下载路径（`<uuid>\downloads`）及 Brave 原生 Profile 显示名称/主题色（真机核验不被首启覆盖），正常运行后不再覆写用户在 Brave 内的手动设置。

## 5. 数据库基线

```sql
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;

CREATE TABLE profiles (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    default_url TEXT,
    theme_color TEXT,
    locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    lifecycle TEXT NOT NULL DEFAULT 'creating'
        CHECK (lifecycle IN ('creating','active','deleting','deleted','error')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_opened_at TEXT,
    deleted_at TEXT
);
CREATE UNIQUE INDEX uq_profiles_live_name
    ON profiles(name_key) WHERE lifecycle <> 'deleted';

CREATE TABLE sessions (
    profile_id TEXT PRIMARY KEY REFERENCES profiles(id),
    generation_id TEXT NOT NULL,
    pid INTEGER,
    process_created_at TEXT,
    executable_path TEXT,
    windows_session_id INTEGER,
    cdp_port INTEGER,
    last_known_state TEXT NOT NULL CHECK (last_known_state IN
        ('stopped','starting','running','background','unknown','error')),
    updated_at TEXT NOT NULL
);

CREATE TABLE pending_operations (
    operation_id TEXT PRIMARY KEY NOT NULL,
    profile_id TEXT NOT NULL REFERENCES profiles(id),
    kind TEXT NOT NULL CHECK (kind IN ('create','delete')),
    phase TEXT NOT NULL CHECK (phase IN (
        'db_reserved','dirs_created','prefs_seeded',
        'verified_stopped','moving_to_trash','moved','committed'
    )),
    target_path TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_error TEXT
);

CREATE TABLE settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
PRAGMA user_version = 1;
```

- `settings` 仅保存非路径类业务偏好（如 `brave_path`、`cdp_port`，默认 `9222`），不重复保存 `data_root`。
- 停留在 `lifecycle = 'error'` 的异常记录允许用户在确认无关联运行进程后通过 GUI 重试恢复或人工移除（释放 `name_key`，非空残留安全移入 `trash`）。

## 6. Brave 启动、受控 CDP 与单开生命周期

### 6.1 Brave 启动参数

通过 Rust `std::process::Command` 直接传参（严禁 `cmd /c` 或 PowerShell 拼接）：

```rust
let mut cmd = std::process::Command::new(&brave_exe);
cmd.arg(format!("--user-data-dir={}", user_data_dir.display()))
   .arg("--remote-debugging-address=127.0.0.1")
   .arg(format!("--remote-debugging-port={}", cdp_port))
   .arg("--new-window");

if let Some(url) = target_url {
    // 严格校验仅允许 https://
    cmd.arg(url);
}
```

> **兼容性说明**：Brave / Chromium 136+ 禁止对默认用户数据目录开启 `--remote-debugging-port`，但**明确允许对自定义独立 `--user-data-dir` 开启**。上述参数完全符合官方机制，且使用本机官方 Brave 稳定版可保留完整 MP4/H.264 视频编码预览能力。

### 6.2 单开互斥与启动流程

1. 获取核心全局单开操作锁。
2. 核验全部活动环境的真实运行状态：
   - 若**目标环境**已 `running`：前置激活其窗口，并向 `http://127.0.0.1:<cdp_port>/json/version` 核验 CDP 是否可用（若该环境之前未带 CDP 启动或端口不匹配，返回明确错误提示关闭后重开）；若为 `background`，用同一 `--user-data-dir` 发 `--new-window` 唤起窗口（**不覆盖**原主进程 PID）。
   - 若**其他受管环境**处于 `running`、`background` 或 `starting`：拒绝启动，返回 `ANOTHER_PROFILE_RUNNING`（附当前占用环境的 `id` 和 `name`），由用户或 AI 先执行优雅关闭后再切换。
   - 若任一环境状态为 `unknown`：保守拒绝，防止未知进程占用或串号。
3. 核验 `127.0.0.1:<cdp_port>` 未被其他无关进程占用（如占用则返回 `CDP_PORT_IN_USE`）。
4. 冷启动 Brave，保存主进程 PID、Win32 FILETIME 创建时间、EXE 路径、会话 ID 与 `cdp_port`。
5. 有界等待（默认 20s）直至同时满足：
   - 核验到所属 Brave **主进程**（命令行匹配规范化 `--user-data-dir` **且不含 `--type=`**，优先以 `NtQueryInformationProcess` + `ReadProcessMemory` 读取同用户 PEB）；
   - 通过 `EnumWindows` + `GetWindowThreadProcessId` 核验到顶层可见窗口；
   - `GET http://127.0.0.1:<cdp_port>/json/version` 返回 `200 OK` 并成功解析 `webSocketDebuggerUrl`。
6. 更新 `last_opened_at` 与 `sessions`，释放锁并返回包含 `cdp_url` 与 `ws_endpoint` 的成功结果。

### 6.3 优雅关闭（`close`）

- 仅针对已核验归属的当前受管环境，枚举其所有顶层窗口发送标准 Win32 `WM_CLOSE`，等待关联主进程与后台子进程完全退出（有界等待默认 10s）。
- **禁止**按进程名全局结束 Brave，也**禁止**默认 `TerminateProcess` 强杀导致登录态数据库损坏；若超时仍有后台残留，返回 `CLOSE_TIMEOUT` 与当前状态（`running` / `background`），提示用户在窗口中确认（例如有未保存弹窗时）。

## 7. AI CLI 与 Chrome DevTools MCP 协作契约

### 7.1 `browsernest-cli.exe` 命令集

stdout 仅输出 UTF-8 JSON，诊断日志输出到 stderr。

| 命令 | 行为 |
|---|---|
| `browsernest-cli list --json` | 列出所有活动环境及核验后的真实状态（上限 2000 条） |
| `browsernest-cli resolve --name "小红书主号" --json` | 按规范化名称精确查询唯一环境；禁止模糊匹配 |
| `browsernest-cli status --id <uuid> --json` | 查询指定环境的运行状态与当前 CDP 端点是否就绪 |
| `browsernest-cli open --id <uuid> [--url https://...] --json` | 单开启动或复用指定环境，等待窗口与 CDP 均就绪后返回连接信息 |
| `browsernest-cli close --id <uuid> --json` | 向已核验的指定环境发送优雅关闭（`WM_CLOSE`），等待彻底退出，用于切号收尾 |
| `browsernest-cli --version` | 输出版本信息 |

`open` 成功输出示例：

```json
{
  "ok": true,
  "id": "b9d56f42-121e-4c74-b451-57a1128c70e3",
  "name": "小红书主号",
  "status": "running",
  "action": "started",
  "window_visible": true,
  "foreground": true,
  "cdp_host": "127.0.0.1",
  "cdp_port": 9222,
  "cdp_url": "http://127.0.0.1:9222",
  "ws_endpoint": "ws://127.0.0.1:9222/devtools/browser/..."
}
```

### 7.2 退出码与错误码

| 退出码 | 代表错误码 |
|---:|---|
| 0 | 成功 |
| 2 | `INVALID_ARGUMENT`、`INVALID_UUID`、`INVALID_NAME`、`INVALID_URL` |
| 3 | `PROFILE_NOT_FOUND`、`NAME_NOT_FOUND` |
| 4 | `ANOTHER_PROFILE_RUNNING`（单开互斥，附当前运行环境信息）、`PROFILE_BUSY`、`STATE_UNKNOWN`、`AMBIGUOUS_NAME` |
| 5 | `BRAVE_NOT_FOUND`、`CDP_PORT_IN_USE`、`CDP_NOT_READY`、`LAUNCH_FAILED`、`WINDOW_NOT_READY`、`LAUNCH_TIMEOUT`、`CLOSE_TIMEOUT` |
| 6 | `CORE_UNAVAILABLE`、`IPC_TIMEOUT`、`INCOMPATIBLE_PROTOCOL`、`SESSION_MISMATCH` |
| 7 | `STORAGE_ERROR`、`UNSAFE_PATH`、`RESPONSE_TOO_LARGE`、`INTERNAL_ERROR` |
| 8 | `SETUP_REQUIRED`、`STORAGE_UNAVAILABLE`、`STORAGE_ID_MISMATCH`、`INSUFFICIENT_SPACE` |

### 7.3 小红书 / 视频号 AI 发布标准闭环

1. **查号**：AI 执行 `browsernest-cli resolve --name "小红书主号" --json` 拿到唯一 `id`。
2. **开环境**：AI 执行 `browsernest-cli open --id <uuid> --url "https://creator.xiaohongshu.com/publish/publish" --json`。
   - 若返回 `ANOTHER_PROFILE_RUNNING`，先向用户确认或调用 `close --id <占用id>` 优雅关闭旧环境后再打开。
3. **CDP 接管**：AI 拿到 `cdp_url`（`http://127.0.0.1:9222`），通过 **Chrome DevTools MCP** 连接当前 Brave 实例。
4. **半自动操作**：
   - 检查是否跳转登录页/出现二维码或滑块验证码：若是，**立即停止操作并通知用户**在可见 Brave 窗口中人工扫码/验证，完成后继续。
   - 通过 CDP 上传本地视频/图片素材、填写标题、正文、话题标签与封面设置。
   - **默认停在发布预览/草稿状态**，向用户汇报并等待人工确认后发布。
5. **切号收尾**：需要发布视频号时，先调用 `browsernest-cli close --id <小红书id> --json` 确认退出，再打开「视频号主号」重复上述流程。

### 7.4 Named Pipe 协议与超时约定

- 管道命名：`\\.\pipe\BrowserNest.v1.<user-sid>.<session-id>`，首实例必须携带 `FILE_FLAG_FIRST_PIPE_INSTANCE` 与 `PIPE_REJECT_REMOTE_CLIENTS`，ACL 限当前用户。
- 消息格式：4 字节小端长度前缀（最大 1 MiB）+ UTF-8 JSON；仅白名单开放 `profile.list`、`profile.resolve`、`profile.status`、`profile.open`、`profile.close`（以及仅限同安装包 GUI 唤醒的内部 `ui.activate`）。
- 超时分层：核心启动等待 20s；优雅关闭等待 10s；Named Pipe / CLI 请求超时 30s（防止超时倒挂）；CLI 自动通过 `current_exe()` 同目录拉起 `browsernest.exe --background` 等待管道就绪超时 8s。

## 8. 工程目录与实施计划

```text
BrowserNest/
├── src/                         # Vue 3 + TypeScript + Naive UI
│   ├── components/
│   ├── views/Profiles.vue
│   ├── views/Settings.vue
│   └── api/
├── src-tauri/                   # Tauri 2 桌面入口与 commands
│   ├── src/main.rs
│   ├── src/commands.rs
│   ├── capabilities/
│   └── tauri.conf.json          # app.windows = []
├── crates/
│   ├── core/                    # 定位、路径校验、SQLite、Brave/PEB、单开与 CDP 探活
│   ├── protocol/                # Named Pipe 协议 DTO 与错误码
│   └── cli/                     # browsernest-cli.exe
├── migrations/0001_init.sql
├── docs/PRD-TDD-v2.0.md
├── Cargo.toml                   # Rust workspace
└── package.json
```

### 里程碑（6 步快速交付）

| 任务 | 工作内容 | 完成标准 |
|---|---|---|
| BN-01 | 初始化 Tauri 2 + Vue 3 + Rust workspace（`core`/`protocol`/`cli`）与基础测试 | GUI 与 CLI 均可在 Windows 本地编译运行 |
| BN-02 | 非 C 盘首次原生目录选择、`StorageLocator`、WebView2 路径重定向、SQLite 与创建/删除/锁定/故障恢复 | 不写 C 盘业务数据；重启持久化、路径安全与崩溃恢复测试通过 |
| BN-03 | 本机官方 Brave 检测、PEB 命令行主进程核验、单开互斥、受控 `127.0.0.1` CDP 启动探活与 `WM_CLOSE` 优雅关闭 | 可稳定启动独立 Brave 且 `http://127.0.0.1:9222/json/version` 可访问；单开切号互斥可靠 |
| BN-04 | 精简桌面 GUI（列表、搜索、主题色区分、单开切号引导、锁定、删除与设置页） | 人工日常管理账号完整可用 |
| BN-05 | Named Pipe 单实例通信、同会话 GUI 唤醒与 `browsernest-cli.exe` 全命令实现 | GUI 与 CLI 共享核心；`resolve → open → close` 稳定输出 JSON |
| BN-06 | 真机端到端联调（BrowserNest + 本机 Brave + Chrome DevTools MCP 实操小红书/视频号草稿流程）与安装包打包 | 端到端 AI 控浏览器上传与填表跑通；完成非 C 盘写入核验并产出安装包 |
