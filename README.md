# BrowserNest

面向 Windows 10/11 x64 + 本机官方 **Brave 稳定版** 的轻量多账号矩阵浏览器管理器，专为「**非 C 盘独立存储 + 单开受控 CDP + 本地 AI / 自定义 Skill 精准控浏览器**」设计。

## 核心特性

- **本体数据随程序 + Brave 非 C 盘隔离**：
  - BrowserNest 自身数据（`browsernest.sqlite3`、`logs\`、`webview2\`、`temp\`、`storage-config.json`）固定保存在本体程序同级的 **`data\`** 文件夹中；
  - Brave 独立用户数据（`profiles\`、`downloads\`、`trash\`、`backups\`）由用户在桌面端「设置」中指定独立的非 C 盘固定 NTFS 目录（绝不落 C 盘）。
- **1 浏览器 = 1 套矩阵号**：单个环境支持绑定多个全局唯一平台账号标签（如 `小红书-01`、`抖音-01`、`视频号-01`、`快手-01`），数据库层防串号。
- **单开互斥 + 受控本地 CDP**：同一时间最多运行一个受管 Brave，仅在 `127.0.0.1:<port>`（默认 `19222`）开放远程调试并探活就绪，供本地 Chrome DevTools MCP / Playwright 等工具直连接管。
- **零污染 CLI**：独立控制台程序 `browsernest-cli.exe`，纯 UTF-8 JSON 输出、无句柄继承卡顿，未打开 GUI 时自动静默拉起后台核心。
- **实用运维工具**：一键清理可再生垃圾缓存（不掉登录态）、冷备份 ZIP（自动滚动保留最近 10 份）与恢复前历史保底快照管理、回收站单条容错与无损恢复、桌面独立快捷方式、置顶排序、多维状态筛选、开机静默自启到托盘、实时事件推送、GUI/CLI 活动记录。

## 快速构建与便携打包

```powershell
# 运行全量单元测试与静态检查
cargo test --workspace
cargo clippy --workspace --all-targets

# 一键构建并打包到 .\release-bundle（可选部署到固定目录、加入用户 PATH、建桌面快捷方式）
.\scripts\package-portable.ps1 -OutDir "E:\Apps\BrowserNest" -AddToPath -CreateDesktopShortcut
```

## AI / Skill CLI 命令速查

所有命令 stdout 均为纯净 UTF-8 JSON，退出码 `0` 表示成功，非 `0` 表示失败（2=参数错误，3=未找到，4=单开冲突/锁定，5=浏览器或 CDP 失败，6=通信异常，7=存储/内部错误，8=未配置非 C 盘目录）。

```powershell
# 1. 列出活动浏览器环境（支持 --page / --limit / --search 分页检索，按稳定 UUID 排序）
browsernest-cli list --page 1 --limit 50 --search "抖音" --json

# 2. 一键查询当前正在运行的唯一受管环境及 CDP 地址 / 一键健康诊断
browsernest-cli active --json
browsernest-cli doctor --json

# 3. 按环境名或任意绑定账号标签精确反查所属浏览器 UUID
browsernest-cli resolve --name "抖音-01" --json

# 4. 一步到位打开“抖音-01”所属浏览器（若其他号开着自动优雅切号），返回 cdp_url、ws_endpoint 与 generation_id
browsernest-cli open --name "抖音-01" --switch --request-id "req-open-001" --json

# 5. 按完整 UUID 打开
browsernest-cli open --id <UUID> --switch --json

# 6. 查询指定环境实时状态与运行代次 generation_id
browsernest-cli status --id <UUID> --json

# 7. 优雅关闭（发送 WM_CLOSE 并在后台驻留时自动补发受控 CDP Browser.close）：支持 --current / --name / --id
browsernest-cli close --current --json
browsernest-cli close --name "抖音-01" --json
browsernest-cli close --id <UUID> --json

# 8. 多 AI 任务并发保护：申请/续期/释放独占租约（均支持 --request-id 幂等），以及断连后按 request_id 查结果
browsernest-cli lease acquire --name "抖音-01" --owner "hermes-task" --ttl-secs 180 --request-id "req-lease-001" --json
browsernest-cli lease heartbeat --lease-id <LEASE_ID> --request-id "req-hb-001" --json
browsernest-cli lease release --lease-id <LEASE_ID> --request-id "req-rel-001" --json
browsernest-cli lease status --json
browsernest-cli request-status --request-id <REQUEST_ID> --json
```

## 稳定性分支：重要兼容性说明

- 新生成的快捷方式经 CLI 进入核心；旧版直接启动 Brave 的快捷方式请手动删除并重新生成。快捷方式不会自动切号。
- 备份与恢复使用 UUID 清单，只允许恢复至原环境；旧 ZIP 暂不支持直接覆盖导入。恢复会保留原数据快照，需人工核验后清理。
- 已有数据库仅允许重新定位至同身份的完整浏览器数据根；请先退出受管浏览器及全部旧版本核心。
- CDP 端口必须通过 PID 与本地 WebSocket 核验。AI 应读取实际返回的 URL；本地 CDP 并非身份认证边界。
- 本分支须通过 Windows CI 与真实 Brave 联调后才能发布。
