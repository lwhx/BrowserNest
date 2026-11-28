# BrowserNest MVP 开发文档（PRD + TDD）

> 版本：V1.2.1（非 C 盘自定义存储 + 工程审校修订；替代 V1.1）
> 平台：Windows 10/11 x64（建议使用仍受安全维护的 Windows）
> 浏览器：本机官方 Brave 稳定版
> 目标：一个可人工管理、可由本地 AI 精确启动指定环境的桌面程序。

## 1. 产品范围

### 1.1 必须实现（P0）

| 编号 | 功能 | 验收要求 |
|---|---|---|
| F01 | 桌面环境列表 | 展示名称、完整 UUID（可复制）、真实运行状态；支持名称或 UUID 搜索 |
| F02 | 新建环境 | 用户填写名称；程序生成 UUID v4 与独立 user-data-dir；首次打开为全新环境 |
| F03 | 打开环境 | 点击打开后启动该 UUID 对应的 Brave；已运行时尝试激活原窗口 |
| F04 | 删除环境 | 用户明确确认；已运行、后台残留或状态不明时禁止删除；安全移入本地回收目录 |
| F05 | 持久化 | 关闭浏览器、关闭管理器、重启 Windows 后保留环境记录及浏览器数据 |
| F06 | 多开 | 多个不同环境可以同时打开；登录数据、缓存、扩展设置等互不混用 |
| F07 | AI 查询 | CLI 返回稳定的 JSON 环境列表、精确名称查询、UUID 状态 |
| F08 | AI 启动 | CLI 仅凭完整 UUID 打开指定环境；无需屏幕识别或鼠标模拟 |
| F09 | 运行状态 | 正确处理已运行、启动中、后台运行、已停止、错误、身份未知 |
| F10 | Brave 设置 | 检测本机 Brave，展示路径及版本；找不到时提示安装或由用户手动选择 |
| F11 | 自定义存储 | 首次运行必须选择非 C 盘、非系统卷的程序数据根目录；支持单独选择浏览器存储根目录；全部受控数据不得回退到 C 盘 |
| F12 | 存储迁移 | 设置中可更改任一根目录；保留 UUID、环境数据和数据库一致性；迁移失败保留原数据 |

环境名称可在桌面程序修改，UUID 和物理目录不得随名称变化。此功能属于轻量便利项，可与 F01 同批完成。删除后移出活动列表；第一版不自动清空回收目录，不提供 AI 删除或永久清空接口。

### 1.2 不做的功能

本版不开发其他浏览器内核、内核修改、自定义设备指纹、代理环境伪装、浏览器自动登录、验证码处理、自动发布、Cookie 导出、远程调试控制、MCP 服务、云同步、账号素材库、文案库、任务排程、团队权限、订阅授权或自建服务器。人工通过官方创作平台发布内容。后续是否增加 MCP 或发布工作流另行确认。

独立 user-data-dir 是浏览器存储隔离，不是设备身份隔离；不承诺平台无法关联不同账号。

## 2. 技术架构

| 模块 | 技术 |
|---|---|
| 桌面 UI | Tauri 2 + Vue 3 + TypeScript + Naive UI |
| 核心 | Rust |
| 本地数据库 | SQLite（建议 rusqlite，启用 bundled） |
| Windows 进程及窗口 | windows crate / Win32 API；必要时采用经验证的进程命令行查询 |
| CLI | Rust + clap，独立控制台程序 |
| 本地通信 | Windows Named Pipe，限定当前 Windows 用户和交互式会话 |
| ID | UUID v4，规范小写带连字符表示 |
| 日志 | tracing，按大小轮转，不记录浏览器会话凭据 |
| 安装 | Tauri NSIS 或 MSI，随包安装 CLI |

```mermaid
flowchart TD
  UI[桌面界面] -->|Tauri IPC| Core[单实例 Rust 核心]
  AI[Hermes / Codex / 其他本地 Agent] --> CLI[browsernest-cli.exe]
  CLI -->|当前用户 Named Pipe| Core
  Core --> DB[(SQLite)]
  Core --> PM[环境与进程管理]
  PM --> A[Brave 环境 A / UUID A]
  PM --> B[Brave 环境 B / UUID B]
  PM --> C[Brave 环境 C / UUID C]
```

桌面 GUI 和 CLI 使用同一个核心逻辑。数据库与进程状态只有一个管理权威，CLI 不自行写 DB，不自行拼接 Brave 路径启动，也不实现第二套环境识别逻辑。无需本地 HTTP 端口，无需公网 API，不需要 Windows 系统服务。

管理器采用单实例。同一 Windows 用户同一交互会话只有一个核心；使用不依赖磁盘路径的用户级互斥锁及根目录占用锁，防止跨会话或切换磁盘期间出现多个写入者。当同一用户同一会话再次启动 GUI（例如此前已被 CLI 拉起 `browsernest.exe --background` 后台核心，或主窗口已最小化/打开）时，新启动的 GUI 通过本地 Named Pipe 发送内部 `ui.activate` 指令唤醒既有核心按需创建或前置显示主窗口，自身随即退出；`--background` 模式在无 GUI 窗口需求时不初始化 WebView2。第二个交互会话检测到占用时返回明确错误，不接管其他会话的窗口。

## 3. 桌面交互

主窗口使用表格或列表，包含：

- 顶部：环境名称/UUID 搜索、新建环境、设置。
- 列：名称、UUID（显示缩写并提供复制完整 UUID）、状态、打开、删除。设置页展示 Brave 路径、版本及数据目录。
- 首次启动：在初始化 SQLite、日志、WebView2 之前，通过 Windows 原生目录选择对话框选择数据根目录；可选择是否单独指定浏览器存储根目录。取消则安全退出，不创建默认数据目录。
- 设置：显示程序数据根目录、浏览器存储根目录、实际可用空间及「浏览」「打开目录」「迁移数据」操作；存在已切换迁移的旧数据副本时，展示其路径、体积与敏感数据提醒，并提供用户二次确认后的单独清理入口。没有完成初始化或根目录不可用时只显示原生诊断/修复界面。
- 故障环境：列表中对处于 `error` 状态的环境显式标出故障原因，并在确认无关联运行进程后提供重试恢复或人工移除入口。
- 新建：输入名称、确认、自动生成 UUID；自动使用全局浏览器存储根目录，不需要逐个环境填写路径或启动参数。
- 打开：未运行则启动；已运行则尝试切换到现有窗口；没有可见窗口但所属浏览器进程明确时可请求同一目录打开窗口；无法确认归属则返回错误。
- 删除：显示具体名称和 UUID，提示将移入本地回收目录、不会自动清空；已运行时禁止操作，提示先手动关闭 Brave 及后台进程。
- 改名（便利项）：仅修改名称和名称索引，不复制、重命名或迁移目录。

第一版不需要批量启动、分组标签、定时任务或进程强制关闭按钮。用户直接通过 Brave 窗口正常关闭浏览器。窗口关闭不等于进程已退出，状态仍须由核心核验。

## 4. 环境身份、自定义存储与磁盘布局（P0）

### 4.1 存储规则与首次启动

不再使用 `%LOCALAPPDATA%\BrowserNest`、`%APPDATA%\BrowserNest`、用户主目录或系统临时目录作为默认程序数据存储。所有 BrowserNest 可控制的持久化数据、缓存和临时文件必须放在用户选定的非 C 盘、非 Windows 系统卷的本地 NTFS 目录。不能因为非系统盘不可用就自动回退到 C 盘；没有合格磁盘则阻止初始化并说明原因。

支持两个根目录：

- `app_root`：必选，数据库及 WAL/SHM、设置、日志、WebView2 数据、程序临时文件、迁移记录等。
- `browser_root`：可选独立指定，保存全部 Brave 环境、浏览器缓存、下载文件、回收数据及环境操作暂存目录。默认是 `<app_root>\browser-store`，也可选择其他非系统盘目录；一个全局浏览器根目录，不支持每个环境随意指定任意路径。

首次启动建议列出本机符合条件的卷和可用空间，优先建议 `D:\BrowserNestData`（D 盘存在且合格时），允许自由浏览；默认建议不等于自动创建。用户确认后校验根目录、权限、实际卷身份与可用空间，创建专用目录和标识文件，初始化 SQLite，再保存定位信息，最后创建 GUI。原生目录选择流程不得先启动 Tauri WebView2，也不得先在默认 AppData 初始化日志插件或 DB。取消选择时退出，不写入业务数据。

示例一：同盘集中存储（默认布局）

```text
D:\BrowserNestData\                        # app_root
├── .browsernest-root.json                  # 安装/根目录身份标识
├── browsernest.sqlite3
├── browsernest.sqlite3-wal                 # 运行时可能存在
├── browsernest.sqlite3-shm
├── logs\
├── webview2\                               # 管理器自身 WebView2 数据
├── temp\                                   # 管理器可控临时文件
├── migrations\                             # 迁移记录与清单
└── browser-store\                          # browser_root
    ├── .browsernest-store.json
    ├── profiles\
    │   ├── a7e38c21-42b1-4ef0-9a63-70d78dc3e912\
    │   │   ├── user-data\
    │   │   │   ├── Default\
    │   │   │   └── Local State
    │   │   └── downloads\
    │   └── b9d56f42-121e-4c74-b451-57a1128c70e3\
    │       ├── user-data\
    │       └── downloads\
    ├── trash\
    └── staging\
```

示例二：分盘存储。`app_root = D:\BrowserNestData`；`browser_root = E:\BrowserNestProfiles`。数据库、WebView2 与日志在 D 盘；`profiles`、`trash`、`staging` 和浏览器下载文件在 E 盘。

### 4.2 根目录定位与 CLI 一致性

应用可执行文件和数据根目录分离，软件安装目录也应允许自定义到非 C 盘，但程序二进制安装位置不是数据根目录。安装、升级与卸载默认不得覆盖或删除用户数据。

为使 GUI 和 AI 的 CLI 在任何工作目录都能定位同一份数据，采用当前 Windows 用户注册表 `HKCU\Software\BrowserNest` 下单一 `StorageLocator` 值保存版本化定位记录（JSON：`schema_version`、`installation_id`、两个根目录的绝对路径、预期卷标识、根标识，以及预留的迁移状态与待清理旧副本记录字段 `migration_state`、`active_operation_id`、`pending_cleanup_sources`，避免后续开发阶段改动定位结构）。其中预期卷标识采用 `GetVolumeNameForVolumeMountPointW` 获取的 Volume GUID（`\\?\Volume{...}\`）与 `GetVolumeInformationByHandleW` 获取的 `VolumeSerialNumber` 组合，防止盘符变动或换盘误认。定位记录只存必要定位元数据，不存环境清单、账号、日志、Cookie 或其他业务数据。注册表本身由 Windows 管理，通常位于系统卷，这是明确的微量系统元数据例外。不得在 C 盘写额外 bootstrap.json 作为默认定位文件。

GUI 与 CLI 共用同一用户、同一定位协议；CLI 不得从当前工作目录、可执行文件位置、任意环境变量或调用参数另行推断数据根目录。后台核心读取并验证定位记录和磁盘标识后才打开 DB；CLI 仍仅通过 Named Pipe 调用核心，不直接读写数据库或修改目录。定位未建立时 CLI 返回 `SETUP_REQUIRED`，不自动创建目录、不弹出配置向导；人工启动 GUI 完成初始化。根目录缺失、无权限、卷标识不匹配或根标识错误时拒绝操作，返回相应存储错误；恢复原磁盘或由用户通过原生修复流程重新定位同一数据集。不得自动初始化一个空数据库来掩盖磁盘丢失。

### 4.3 路径与数据安全不变量

1. UUID v4 在创建时生成，永久不变；删除后不重新分配给其他环境。
2. `user-data-dir = <browser_root>\profiles\<uuid>\user-data`；下载目录为同一 UUID 下的 `downloads`。由已验证的根与 UUID 推导，不能通过 UI/CLI 输入单个环境的任意数据路径。由于 Chromium/Brave 没有官方命令行参数可直接指定默认下载目录，核心仅在**首次新建环境**以及**存储迁移完成且目标环境已确认停止时**，通过写入/更新 `<user-data-dir>\Default\Preferences` 的 `download.default_directory` 与 `savefile.default_directory` 字段设置默认下载路径（须在真机验证 Brave 首次启动不会重置该预置配置）；环境运行期间或正常运行之后不再覆盖用户在 Brave 内的手动修改。缓存默认由 Brave 在 profile 内管理，必要时仅使用经过测试的官方参数将可控磁盘缓存放到该环境目录内；禁止共享缓存。
3. 所有环境只使用 Brave；不能指向 Brave 默认用户目录，不能两个环境指向同一真实路径。不能选磁盘根目录、Windows 系统目录、程序安装目录或任意非专用的非空目录作为数据根。默认嵌套布局只允许 `browser_root = <app_root>\browser-store`；独立布局的两个根不得互相包含或重合。
4. 两根均为本地固定 NTFS 卷上的专用目录（以 `GetDriveTypeW == DRIVE_FIXED` 且文件系统为 `NTFS` 校验，排除可移动盘 `DRIVE_REMOVABLE`、网络盘 `DRIVE_REMOTE`、光驱及内存盘）。拒绝 C 盘及 Windows 系统卷的真实位置、UNC/网络盘、路径穿越及不支持的 reparse point（符号链接、目录联接等）。严格区分用户输入层与内部 I/O 层：用户输入层拒绝相对路径、`\\.\`、`\??\` 设备路径及任意含 `\\?\` 的原始输入；通过规范化、实际文件句柄路径、卷身份与祖先验证后的内部文件操作（创建、移动、迁移、回收）及程序 Manifest 启用 `longPathAware` 与 `\\?\` 扩展长度路径前缀，防止 Chromium 扩展、IndexedDB 与缓存目录超过 260 字符 `MAX_PATH` 导致失败。创建目录和移动/删除/迁移时重新检查。遇到权限变化、磁盘断开、写入失败或空间不足停止相关操作，不切换到 C 盘。
5. 名称去除首尾空白后长度限制为 1–80 个 Unicode 标量值；禁止控制字符（含 `\r`、`\n`、`\t`）、零宽字符及纯空白；其余常规可见字符（中文、英文、数字、空格及常见标点符号）均允许。统一执行 NFKC + Unicode 小写化产生 name_key，同一活动环境名称键唯一。改名使用同一规则。
6. 数据库不读取、不存储平台密码、Cookie 或登录令牌。浏览器自己管理登录数据；登录状态是否有效仍由平台及用户决定。选定根目录使用当前用户适当 ACL，拒绝不可信写入者；迁移保留或重新施加必要权限。
7. 不在两台电脑上同时共享使用同一个浏览器数据目录或 SQLite 文件。跨机器迁移登录状态不在本版范围。
8. WebView2 数据必须在创建任何 WebView 前显式设置绝对路径 `<app_root>\webview2`（例如 Tauri `WebviewWindowBuilder::data_directory`），`tauri.conf.json` 中禁用自动创建默认窗口（`app.windows = []`），审查所有插件的默认路径。日志、SQLite 临时文件（固定 `PRAGMA temp_store = MEMORY`）、下载默认路径、更新下载暂存（如启用）与应用自身临时文件均按本规范配置并验证。不要改变全系统 TEMP/TMP、系统注册表配置或 Brave 安全机制。下载路径由核心按上述规则在 Profile 初始化及迁移阶段配置，用户在 Brave 内主动另存或修改设置属于用户行为。
9. 本规范针对应用可控数据，不保证 Windows、WebView2 Runtime、Brave 官方更新程序、系统分页、系统崩溃报告、Windows 文件对话框历史等第三方/系统级组件在 C 盘绝对零写入。Brave 的二进制及 Windows 运行时允许按官方方式安装更新；不得以关闭安全更新换取零写入。必须对干净测试账户执行实测并记录剩余不可控写入。

### 4.4 设置中的目录变更与迁移（P0）

用户可独立变更 `app_root` 或 `browser_root`，也可一次变更两个。默认合并布局下迁移 app_root 时，默认随之迁移 browser_root；若显式指定独立浏览器根目录，则保持其位置，除非用户要求同时迁移。根位置改变不改变 UUID。仅人工 GUI 可发起迁移；CLI 无权修改根路径。

- 设置界面显示源、目标、要移动的数据范围、预计体积和剩余空间。目标必须是符合安全规则的空专用目录（或可核验的本次迁移暂存目录），不能合并不明数据，不能与原目录或其他环境产生非法重叠。
- 迁移前确认所有受管 Brave 实例与后台进程已退出，无法核验则拒绝。获取独立于根路径的全局维护锁，拒绝新建、删除、打开与并发迁移；无须关闭不相关的普通 Brave。
- 明确区分在线与离线迁移路径：
  - **仅变更 `browser_root`**（不涉及 `app_root`）：由于不移动正在占用的 SQLite 与 WebView2 数据，可由单实例核心在持有全局维护锁期间在线执行复制、校验与定位切换，无需重启 GUI。
  - **涉及 `app_root` 变更**：采用两级锁反向交接，由同一安装包内同目录受信任的原生迁移辅助程序（`migration-helper`）离线接管。交接顺序：主进程先写入持久化迁移意图并保持主锁，启动 `migration-helper`（传入主进程 PID）；`migration-helper` 先获取全局维护锁并回传就绪信号后，主进程再 checkpoint 并关闭 SQLite 连接、停止日志、关闭管理器 WebView2 并退出；`migration-helper` 通过 `WaitForSingleObject` 确认主进程句柄完全退出且文件不再被占用后再开始迁移，彻底消除旧核心退出与新进程抢锁之间的竞态窗口。迁移过程可用原生进度对话框显示，不另建默认 WebView。
- 写入持久化迁移意图、操作 UUID、源/目标身份和清单。使用 `\\?\` 扩展路径以受控方式复制到目标（兼容 Chromium 超长路径），验证文件数、大小和内容校验值（关键及持久化文件），验证 ACL、根标识、SQLite `integrity_check`、活动 UUID 到 user-data 目录的完整对应关系；若 `browser_root` 发生路径变化，须同步更新各活动环境 `Default\Preferences` 中的默认下载目录为新位置。数据库及浏览器完整数据必须保留，包含回收目录；允许明确可再生成的缓存不复制，但不得误丢登录数据。跨卷不能依赖一次目录 rename；源在确认切换前不得删除。
- 校验通过后将两个根定位信息与待清理旧副本记录一次更新为同一 `StorageLocator` 记录（写入并复读确认），标记完成，再启动核心与 GUI（或结束在线维护锁）；重新核验磁盘及 DB。失败或中断时以定位记录和迁移标记判断阶段：未提交则原数据继续权威使用；已提交则只使用已核验的新根，不自动切回旧数据。不能判定时停止所有打开操作，保留两份数据并由用户诊断。迁移状态与最小恢复信息应在旧/新根及必要定位记录中可恢复，不能依赖内存状态。
- 切换成功后旧数据标记为非活动保留副本并登记在 `pending_cleanup_sources` 中，不自动删除；用户确认新位置可用后，可在设置页通过专门的 `cleanup_migrated_source` 接口单独清理，清理前须重新验证路径、卷身份与非活动标识。绝不同时允许两个根成为活跃数据集。显示旧副本含敏感登录数据且占用磁盘空间。迁移保持同一 Windows 用户的原始浏览器数据，不保证平台永不要求重新登录。

## 5. 数据库基线

启动时执行版本化迁移，开启外键。SQLite 在本地磁盘采用 WAL，设置合理 busy_timeout；数据库操作短事务，禁止在长时间等待浏览器启动时持有写事务。

```sql
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;

CREATE TABLE profiles (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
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

时间字段统一 UTC ISO 8601；进程创建时间另外保留 Win32 返回的可精确比对值（例如以十进制字符串存储 FILETIME），不得只保存四舍五入后的秒级时间。物理目录由 UUID 推导，不存可任意修改的 user-data-dir 字段。

`last_known_state` 仅为历史快照，不代表进程当前一定存在。两个存储根以定位记录为唯一配置权威，不在 SQLite `settings` 中维护可冲突的第二份路径。SQLite 主文件及 WAL/SHM 均位于 app_root，`PRAGMA temp_store = MEMORY` 确保排序和临时表不写入系统 `%TEMP%`。核心启动时必须重新核验。对于停留在 `lifecycle = 'error'` 的异常记录，GUI 允许在核验无关联运行进程后执行“重试恢复”或“人工移除”（移除后置为 `deleted` 并释放被占用的 `name_key`，如有残留非空目录按规则安全移入 `trash`）。

## 6. Brave 检测与启动

检测已保存的有效安装路径、Windows 注册表 App Paths、官方常见用户级和系统级安装目录；找不到则提示安装 Brave，或由桌面用户选择有效的 Brave 可执行文件。校验路径、可执行文件及版本信息；对于非标准路径提示确认来源。只支持可信 Brave，不支持任意 EXE。不要从未知地址下载或执行浏览器，不禁用浏览器自动安全更新。

示例启动命令（仅说明原理）：

```powershell
$brave = 'C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe'
$profile = 'b9d56f42-121e-4c74-b451-57a1128c70e3'
$browserRoot = 'E:\BrowserNestProfiles' # 示例；正式程序从已验证的定位记录取得
$dir = Join-Path $browserRoot "profiles\$profile\user-data"
Start-Process -FilePath $brave -ArgumentList "--user-data-dir=`"$dir`"", '--new-window'
```

正式程序使用 Rust `std::process::Command` 直接传递参数：

```rust
// 示意；实际执行前必须验证 executable、UUID、数据路径和进程状态。
let mut data_arg = std::ffi::OsString::from("--user-data-dir=");
data_arg.push(user_data_dir.as_os_str());
let child = std::process::Command::new(&brave_exe)
    .arg(data_arg)
    .arg("--new-window")
    .spawn()?;
```

禁止用 `cmd /c`、PowerShell 拼接任意用户输入，禁止向 AI 提供自定义启动 flags、任意 executable、远程调试端口等能力。保持 Brave 原生安全功能。P0 默认打开浏览器页面，不增加特定站点自动化。

## 7. 进程生命周期和并发

### 7.1 状态

| 状态 | 定义 |
|---|---|
| stopped | 已确认没有所属浏览器进程占用目录 |
| starting | 启动任务正在执行 |
| running | 已核验所属浏览器主进程，存在可见窗口 |
| background | 已核验所属浏览器进程，但没有可见窗口 |
| unknown | 无法安全确认进程或数据目录归属 |
| error | 操作失败，必须结合真实占用情况决定是否可继续 |

### 7.2 启动算法

1. 从 SQLite 查询活动环境，按 UUID 获取互斥锁，避免 GUI 与 AI 同时操作同一个环境。
2. 验证 UUID、Brave 安装、真实目录、生命周期、未完成文件操作及现有占用。
3. 如果已运行且归属已确认，枚举所属顶层窗口并尝试激活；不创建新的数据目录。Windows 可能限制前台激活，返回真实结果。
4. 如果仅后台运行且归属明确，可用同一数据目录请求打开新窗口（`--new-window`），再核验实际窗口；不得误启动默认 Brave。注意该请求拉起的新 `brave.exe` 进程会通过 Chromium `ProcessSingleton` 通知既有主进程开窗后立即退出，核心**不得**用此瞬退进程 PID 覆盖 `sessions` 中已记录的主进程 PID，而应保留并重新核验原主进程及新出现的顶层窗口。
5. 如果未知或目录被不明进程占用，返回错误，不删除锁文件、不强行启动。
6. 若已停止（冷启动），先记录启动意图和 generation_id，再创建 Brave 进程；尽快保存该主进程的 PID、创建时间、实际 EXE 路径、当前用户/会话及必要进程句柄。
7. 结合所属主进程与顶层窗口核验结果，有界等待（暂定 20 秒，实测调整）。初始子进程退出不代表 Brave 启动失败或完全停止，须通过进程枚举规则重新核验目标主进程是否已就绪。
8. 返回真实结果，更新 last_opened_at 和状态；释放锁。

同时启动多个不同环境时，建议默认最多两个启动任务并发（不限制已创建环境数量，也不硬限制运行环境总数）。资源不足时显示真实错误。第一版不需要批量启动界面。

### 7.3 进程归属与重启恢复

PID 可能重用；进程身份必须核验 PID + 创建时间 + 真实 EXE + 当前用户/会话 + 数据目录。优先使用持有的进程句柄；管理器重启后以持久化会话信息为线索，再核验实际进程。必要时枚举当前用户、当前会话的浏览器主进程：判定为主进程必须同时满足可执行文件匹配可信 Brave、命令行解析出的规范化 `--user-data-dir` 与目标完全一致，且命令行**不含 `--type=`**（排除 Renderer、GPU、Utility、Crashpad 等子进程）。命令行读取优先采用 Win32 `NtQueryInformationProcess` + `ReadProcessMemory` 读取同用户目标进程 PEB（避免 WMI 高延迟与服务异常）；若因目标进程以更高完整性级别（如管理员提权）运行导致 `OpenProcess` 返回 `ERROR_ACCESS_DENIED`，须保守归类为 `unknown`。不得用窗口标题、浏览器名称、父 PID 或目录名字的部分字符串猜测归属。

使用 `EnumWindows` + `GetWindowThreadProcessId` 等 Win32 API 定位已验证的窗口。尝试正常激活窗口；Windows 不允许抢占前台时返回 `foreground=false`，不要伪造成功。

退出管理器不主动关闭 Brave。下次打开管理器或 CLI 请求时，重新发现运行中的环境。后台残留、命令行不可访问、身份冲突等不确定情况须保守处理。禁止按进程名全局结束 Brave，也不删除 Chromium 的进程锁文件。

## 8. 新建与删除的文件一致性

SQLite 与文件系统没有共同原子事务。使用 `pending_operations` 保存意图，按阶段推进并能在重启后恢复。每个环境操作互斥，尤其禁止删除与启动同时进行。

**新建：** 校验名称唯一 → 事务写 `profiles/creating` 与 `create` intent（`phase = db_reserved`）→ 在 `browser_root` 下创建受控 UUID 目录、`user-data` 与 `downloads` 子目录（`phase = dirs_created`）→ 初始化 `Default\Preferences` 下载目录配置（`phase = prefs_seeded`）→ 事务更新 `active` 并清除 intent（`phase = committed`）。若失败或崩溃，只在可明确判断安全的情况下清理未完成空目录；保留可能含数据的目录并将状态标记为 `error` 给出诊断。

**删除：** 用户在 GUI 确认 → 重新核验进程全部退出、目录真实位置 → 事务记录 `deleting` 与 `delete` intent（`phase = verified_stopped`，写入 `target_path = trash\<uuid>`）→ 更新 `phase = moving_to_trash` 并在 `browser_root` 的同一个本地卷内通过扩展长度路径将整个 UUID 目录移动到 `trash\<uuid>`（`phase = moved`）→ 事务标记 `deleted` 并结束 intent（`phase = committed`）。移动失败则不从列表消失，状态需可重试。删除后 UUID 不再可启动。回收文件不会自动清空，恢复/清理的完整 UI 留到后续；GUI 明示回收位置。此 MVP 不允许 CLI 删除。

启动时检查未完成操作：依据 DB 状态、源目录、目标目录与验证结果继续或回滚。无法确定时保留文件、阻止破坏性操作并显示故障。不能凭猜测删除目录。禁止对用户目录或其他环境做递归清理。

## 9. AI 调用契约（P0 必须交付）

### 9.1 命令

安装程序随附 `browsernest-cli.exe`，建议提供安装目录固定路径和可选用户 PATH 注册。CLI 是独立控制台程序，stdout 只输出 UTF-8 JSON，日志和诊断输出到 stderr。`--json` 显式可用；无该参数也默认 JSON。

| 命令 | 行为 |
|---|---|
| `browsernest-cli list --json` | 列出全部活动环境和核验后的状态 |
| `browsernest-cli resolve --name "小红书账号 02" --json` | 按完整规范化名称查询唯一环境；禁止模糊选择 |
| `browsernest-cli status --id <uuid> --json` | 查询指定环境的当前状态 |
| `browsernest-cli open --id <uuid> --json` | 打开指定环境；已运行时尝试激活 |
| `browsernest-cli --version` | 输出 CLI 版本（不访问浏览器数据） |

`list` 成功输出顶层 JSON 数组（无环境时为 `[]`，单次最多返回 2000 条活动环境；超出上限返回错误码 `RESPONSE_TOO_LARGE` 与退出码 7，不做截断）。注意输出契约：`list`、`resolve`、`status` 成功时直接返回数组或单对象（无外层 `ok` 字段，便于脚本及 `jq` 直接消费）；`open` 成功及所有命令失败时返回带 `"ok": true/false` 的对象；调用方必须始终优先依据进程退出码（0 为成功，非 0 为失败）判定结果：

```json
[
  {
    "id": "b9d56f42-121e-4c74-b451-57a1128c70e3",
    "name": "小红书账号 02",
    "status": "stopped"
  }
]
```

`resolve` / `status` 成功输出同结构单个对象。`open` 成功输出：

```json
{
  "ok": true,
  "id": "b9d56f42-121e-4c74-b451-57a1128c70e3",
  "name": "小红书账号 02",
  "status": "running",
  "action": "started",
  "window_visible": true,
  "foreground": false
}
```

`action` 为 `started`、`reused` 或 `reopened_window`。`foreground` 是核验结果，false 不代表指定环境启动失败。如果只确认后台进程而没有可见窗口，则返回非零退出码和 `WINDOW_NOT_READY`，并附 background 状态；不能声称已成功打开可见浏览器。允许 `status` 返回 `unknown` 表示无法确认。

失败输出示例：

```json
{
  "ok": false,
  "code": "PROFILE_NOT_FOUND",
  "message": "指定 UUID 对应的活动环境不存在。",
  "id": "b9d56f42-121e-4c74-b451-57a1128c70e3"
}
```

| 退出码 | 含义 / 代表错误码 |
|---:|---|
| 0 | 成功 |
| 2 | INVALID_ARGUMENT、INVALID_UUID、INVALID_NAME |
| 3 | PROFILE_NOT_FOUND、NAME_NOT_FOUND |
| 4 | AMBIGUOUS_NAME（仅当数据库唯一索引遭外部破坏或异常迁移时的防御性告警）、PROFILE_BUSY、STATE_UNKNOWN |
| 5 | BRAVE_NOT_FOUND、LAUNCH_FAILED、WINDOW_NOT_READY、LAUNCH_TIMEOUT |
| 6 | CORE_UNAVAILABLE、IPC_TIMEOUT、INCOMPATIBLE_PROTOCOL、SESSION_MISMATCH |
| 7 | STORAGE_ERROR、UNSAFE_PATH、RESPONSE_TOO_LARGE、INTERNAL_ERROR |
| 8 | SETUP_REQUIRED（首次配置未完成）、STORAGE_UNAVAILABLE（磁盘/权限异常）、STORAGE_ID_MISMATCH（卷或根身份不符）、INSUFFICIENT_SPACE（空间不足）、MIGRATION_IN_PROGRESS（迁移维护中） |

非法命令也要输出机器可读错误；不泄露登录凭据。AI 不应通过重复尝试随机选择其他环境来处理失败。

### 9.2 调用流程

用户向 AI 说“打开小红书账号 02” → AI 执行精确 `resolve` → 获得 UUID → 执行 `open --id` → 检查退出码、id、status 及 window_visible → 如失败向用户说明，不打开其他账号。也可先 `list` 后选定 UUID。相似名称或部分匹配不能直接启动；无法确定唯一环境时由用户指定。

只授予 AI `list`、`resolve`、`status`、`open`。不向 CLI 暴露新建、删除、读取 Cookie、导出密码、任意 Shell、网页控制或任意启动参数。AI 如需自动化网页操作，属于独立需求，不在本版实现。

CLI 可由本机能执行 Windows 程序的 Agent 使用；若 Agent 运行在 WSL，须验证 WSL Interop、Windows EXE 路径、输出编码及对应的交互会话；若 AI 只运行在远程云端且无本机执行权限，则不能直接调用。没有必要为了这一目标开发 MCP 或开放远程访问。

## 10. GUI 与 CLI 的统一核心

### 10.1 核心方法

```text
list_profiles() -> ProfileSummary[]
resolve_profile(exact_name) -> ProfileSummary
get_profile_status(uuid) -> ProfileSummary
create_profile(name) -> ProfileSummary
rename_profile(uuid, name) -> ProfileSummary
open_profile(uuid) -> OpenResult
delete_profile(uuid, gui_confirmation) -> DeleteResult
resolve_error_profile(uuid, action, gui_confirmation) -> ProfileActionResult
get_brave_installation() -> BraveInstallation
set_brave_installation(path) -> BraveInstallation
get_storage_locations() -> StorageLocations
validate_storage_locations(app_root, browser_root) -> StorageValidation
request_storage_migration(app_root, browser_root, gui_confirmation) -> MigrationResult
cleanup_migrated_source(operation_id, gui_confirmation) -> CleanupResult
```

GUI Tauri commands 调用上述方法；首次原生配置/恢复共用核心的路径验证和定位模块。Named Pipe 对 CLI 仅开放列表、精确查询、状态、打开（`profile.list`、`profile.resolve`、`profile.status`、`profile.open`），另仅允许同安装包 GUI 单实例唤醒发送 `ui.activate`（CLI 命令行不暴露该命令）；不得向管道暴露配置、迁移、清理、故障处置或目录写入接口。前端不得自行访问文件系统或启动任意进程。Tauri capabilities 最小化；仅加载本地可信应用页面。

### 10.2 Named Pipe 协议

建议命名 `\\.\pipe\BrowserNest.v1.<user-sid>.<session-id>`（由程序生成）。服务端创建首个管道实例必须携带 `FILE_FLAG_FIRST_PIPE_INSTANCE`（防止同用户管道抢注）与 `PIPE_REJECT_REMOTE_CLIENTS`（拒绝远程客户端），ACL 限当前 Windows 用户和必要系统主体；服务端核验调用者的 Windows 会话及协议版本。仅供当前交互桌面本地使用，不能依赖管道名称保密。进程权限、桌面会话不一致或请求过大时安全拒绝。

使用长度前缀（4 字节小端无符号整数，最大消息 1 MiB）+ UTF-8 JSON；每条连接处理有限请求，设置分层超时：核心浏览器启动等待上限 20 秒，Named Pipe 单次请求与 CLI 侧总等待超时须大于启动上限（建议默认 30 秒，防止超时倒挂将正常慢启动误判为 `IPC_TIMEOUT`），CLI 拉起 `--background` 等待管道就绪独立超时 8 秒。请求具备协议版本、request_id、method、params；响应匹配 request_id，携带 result 或 error。只接受严格白名单方法和参数，拒绝未知字段及超长请求。`profile.list` 单次上限为 2000 条活动环境，超过上限返回 `RESPONSE_TOO_LARGE` 错误，不得截断后误选环境。

```json
{
  "version": 1,
  "request_id": "1dcab5a3-070e-4f5c-89f8-55133a71d620",
  "method": "profile.open",
  "params": {
    "id": "b9d56f42-121e-4c74-b451-57a1128c70e3"
  }
}
```

CLI 若发现核心未运行且已完成目录配置，必须基于 `std::env::current_exe()` 定位同一安装目录下受信任的 `browsernest.exe`（严禁从 `PATH` 或当前工作目录搜索）并以 `--background` 启动单实例核心，等待管道就绪并完成请求；不自动拉起 GUI 主窗口，也不初始化 WebView2。多个 CLI 同时请求时，必须通过单实例机制去重。核心就绪前先校验根定位、完成迁移状态检查及 DB/进程恢复。首次未配置、目录错误或迁移中也需返回稳定 JSON 错误，不能只表现为管道超时；后台模式不弹出向导或建立默认数据。CLI 超时不代表任务取消；用 status 查询实际结果。同一 UUID 重复 open 保持幂等（核验后复用所属浏览器）。

GUI 关闭时可退出管理器；被 CLI 隐式拉起的实例可后台运行（可通过托盘退出）。退出不结束已运行的 Brave。跨会话启动、系统服务、网络连接均非目标。

## 11. 工程目录与构建

```text
BrowserNest/
├── src/                         # Vue UI
│   ├── components/
│   ├── views/Profiles.vue
│   ├── views/Settings.vue
│   └── api/
├── src-tauri/                    # Tauri 桌面进程
│   ├── src/main.rs
│   ├── src/commands.rs
│   ├── capabilities/
│   └── tauri.conf.json
├── crates/
│   ├── core/                     # 环境、数据库、文件、Brave、进程状态、存储定位及迁移
│   ├── migration-helper/         # 原生离线迁移辅助程序
│   ├── protocol/                 # 请求响应 DTO、错误码和协议
│   └── cli/                      # 独立 Windows 控制台程序
├── migrations/0001_init.sql
├── tests/
├── docs/PRD-TDD.md               # BN-01 时将当前根目录开发文档归档至此
├── .github/workflows/windows.yml
├── Cargo.toml                    # Rust workspace
└── package.json
```

采用 Cargo workspace；具体路径和 crate 名称可调整，但 GUI 和 CLI 共享协议定义，只有核心负责启动、进程核验及 DB 写入。CLI 不直接依赖 WebView2，不把登录数据复制进安装包。

Windows 开发依赖：Rust stable MSVC、Node.js LTS、Visual Studio C++ Build Tools、WebView2、Git、官方 Brave stable。

```powershell
npm create tauri-app@latest
# 选择 Vue + TypeScript；按项目结构调整初始化模板
npm install
npm run tauri dev
npm run tauri build
```

构建流程另行编译 `browsernest-cli.exe` 与迁移辅助程序，将它们与 GUI 安装在同一可信目录，确保 CLI 在全新 Windows 用户账户可运行；不得假设 Tauri 会自动将 workspace 的所有二进制打包。正式发布提供 SHA-256 校验值，具备条件时签名安装包；未签名必须明确告知。

## 12. 实施顺序与交付门禁

| 任务 | 工作内容 | 完成标准 |
|---|---|---|
| BN-01 | 初始化 Tauri、Rust workspace、CLI 协议与 Windows CI | GUI 与 CLI 均可编译；基础测试通过 |
| BN-02 | 非系统盘首次配置、根定位（预留迁移元数据字段）、WebView2 与临时路径重定向、SQLite（含 `temp_store = MEMORY`）、UUID、创建/删除事务及 `error` 态恢复 | 不回退 C 盘；持久化、路径安全和崩溃恢复测试通过 |
| BN-03 | Brave 检测和单环境启动 | 新环境打开正确独立目录，不触碰默认 Brave |
| BN-04 | 进程识别、重启恢复、多开并发及窗口激活 | 可靠区分至少两个同时运行的环境 |
| BN-05 | 精简桌面 GUI | 新建、搜索、复制 UUID、打开、删除、设置可用 |
| BN-06 | Named Pipe + CLI | GUI、AI 请求共享同一核心，精准 UUID 调用成功 |
| BN-07 | 目录迁移辅助程序、设置与故障恢复 | 同盘/跨盘迁移保留 UUID 和数据；中断恢复、源数据保护通过 |
| BN-08 | Windows 真机回归与安全复审 | 所有强制验收项通过，含磁盘写入审计，编译并产出安装包 |

不得在 P0 通过前增加非目标功能。每个任务提交独立变更，带自动化测试。需要 Windows 真机核验的事项不可用 mock 结果替代；未测试功能不能标为已通过。

## 13. 验收矩阵

| ID | 测试 | 预期 |
|---|---|---|
| T01 | 新建三个环境 | 三个不同 UUID，三个唯一真实数据目录 |
| T02 | 两个环境登录测试账号 | 各自 Cookie/登录数据隔离；用本地测试站或获授权账号验证 |
| T03 | 同时打开 A 与 B，另开普通 Brave | 三者互不混用数据目录 |
| T04 | GUI 与 CLI 同时打开同一 UUID | 只有该环境运行；不得创建额外数据目录 |
| T05 | AI 用完整 UUID 打开 B | B 的窗口可见或明确返回错误；不打开 A 或默认 Brave |
| T06 | 改名后使用原 UUID | 仍打开同一目录与登录状态 |
| T07 | 输入不存在 UUID、无效 UUID、相似名称 | 返回 JSON 错误，不回退其他环境 |
| T08 | 管理器退出、Brave 继续运行，再运行 CLI | 正确恢复状态并复用已有环境 |
| T09 | Brave 窗口关掉但后台进程残留 | 状态 background，禁止删除 |
| T10 | PID 重用、权限不足、命令行核验失败 | 不误判归属；unknown 或明确错误 |
| T11 | 删除运行中的环境 | 拒绝，不移动文件 |
| T12 | 删除停止环境 | 仅移动目标 UUID 目录，其他环境与默认 Brave 不受影响 |
| T13 | 创建/删除过程被中断 | 重启后可恢复或安全停在故障状态，不丢失其他数据 |
| T14 | 目录穿越、符号链接、错误 reparse point | 拒绝越界文件操作 |
| T15 | Brave 未安装、路径失效或无法执行 | 可诊断错误，不启动其他程序 |
| T16 | CLI 中文名称、空格路径与 JSON 输出 | UTF-8 正确，输出可稳定解析 |
| T17 | CLI 在管理器未打开时启动 | 启动当前用户后台核心并精准打开环境 |
| T18 | Named Pipe 非授权用户/会话、恶意消息 | 安全拒绝；不执行任何非白名单方法 |
| T19 | Windows 重启 | 环境列表与 UUID 持久，状态重新核验 |
| T20 | Brave 官方升级 | 同一环境继续使用自身数据；不覆盖、不降级内核 |
| T21 | CLI 启动超时、窗口前台激活被拒绝 | 真实反馈，查询状态，不谎报成功 |
| T22 | 同名环境、改名冲突 | 拒绝重复规范化名称，UUID 不变 |
| T23 | 安装包在干净 Windows 环境安装 | GUI、CLI、设置与卸载行为均符合预期；卸载默认保留用户数据 |
| T24 | 首次启动选择 D 盘、含中文及空格的路径 | SQLite、WAL/SHM、日志、WebView2、临时文件均使用选定非系统盘 |
| T25 | 首次启动取消，或只有 C 盘可用 | 安全退出或返回 SETUP_REQUIRED；不创建 C 盘业务目录 |
| T26 | app_root 在 D 盘，browser_root 在 E 盘 | GUI/CLI 精确打开 UUID；在 `brave://version` 核实实际 Profile Path；缓存及默认下载在对应环境根 |
| T27 | C 盘、系统卷别名、网络盘、重叠根、磁盘根、已有无关文件目录 | 拒绝危险路径；不覆盖其他数据 |
| T28 | 删除环境且浏览器根位于另一卷 | 仅在同一浏览器卷内移动到 trash，程序数据库状态正确 |
| T29 | 目录不存在、权限丢失、数据盘断开、盘符被另一个卷占用、空间不足 | 明确报错，不自动重建空库或回退到 C 盘；不打开默认 Brave |
| T30 | GUI 关闭后从不同工作目录调用 CLI；迁移后再次执行 | 统一定位到当前权威根；同一 UUID 不变 |
| T31 | Brave 或后台进程仍在运行时请求迁移 | 拒绝迁移，不破坏现有数据 |
| T32 | 修改应用根、单独修改浏览器根、两根同时变更 | SQLite、环境 UUID、配置与浏览器数据一致；原数据保留至用户确认 |
| T33 | 模拟复制失败、磁盘空间不足、迁移中断及定位提交前后崩溃 | 正确恢复唯一权威根；不丢原数据、不盲目切换、不启用两个根 |
| T34 | 迁移期间 GUI/CLI 并发打开环境 | 拒绝请求并返回 MIGRATION_IN_PROGRESS；无竞态窗口 |
| T35 | 干净 Windows 账户使用 Process Monitor 审计首次启动、启动 Brave、迁移与卸载 | 可控业务数据、WebView2、日志及临时文件不在 C 盘；记录 Windows/第三方不可控写入及定位元数据例外 |

## 14. 最终交付与暂定决策

交付：完整源码、数据库迁移、Windows 安装包、CLI 命令参考、README、AI 调用示例、测试报告、CI 构建配置。用户不要求第一版直接接入 Hermes Skill；CLI 已提供供本地 AI 使用的入口，后续可在不修改核心的情况下编写适配 Skill。

暂定决策：沿用 BrowserNest 名称与上一版 Tauri/Rust/Vue 技术栈；支持两个全局存储根、默认同盘、严格禁止 C 盘及 Windows 系统卷作为可控数据根；用户级注册表仅保存微量定位元数据；同一 Windows 用户内离线迁移；不逐环境自由指定路径；采用同用户本地 Named Pipe + 控制台 CLI；删除使用本地回收目录而非立即永久清除；P0 仅 Brave、仅 Windows、本地单用户。未指定开源协议、安装包签名及并发性能目标，待实际开发与测试确定。不假设 Windows 上已完成编译或运行测试。

参考（供实现阶段验证实际 API 与版本）：
- Tauri 2：https://v2.tauri.app/
- Chromium user-data-dir：https://chromium.googlesource.com/chromium/src/+/main/docs/user_data_dir.md
- Windows Named Pipe Security：https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights
- Windows Named Pipe Client Process ID：https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getnamedpipeclientprocessid
- Windows EnumWindows：https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-enumwindows
- SQLite WAL：https://sqlite.org/wal.html
- Tauri WebviewWindowBuilder data_directory：https://docs.rs/tauri/latest/tauri/webview/struct.WebviewWindowBuilder.html#method.data_directory
- Windows 写入审计（Process Monitor）：https://learn.microsoft.com/en-us/sysinternals/downloads/procmon

