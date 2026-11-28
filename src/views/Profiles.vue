<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  NAlert,
  NButton,
  NCard,
  NCheckbox,
  NDropdown,
  NDynamicTags,
  NEmpty,
  NForm,
  NFormItem,
  NInput,
  NModal,
  NPagination,
  NSpace,
  NSwitch,
  NTag,
  useMessage,
  type DropdownOption,
} from "naive-ui";
import {
  api,
  formatBytes,
  formatProfileSize,
  parseError,
  type ProfileDetail,
  type ProfileRuntimeChangedEvent,
  type ProfileSizeUpdatedEvent,
  type ProfileStatus,
  type RollbackSnapshot,
} from "../api/client";
import ProfileSnapshotsModal from "../components/ProfileSnapshotsModal.vue";
import ProfileSwitchModal from "../components/ProfileSwitchModal.vue";

const message = useMessage();

const loading = ref(false);
const busyId = ref<string | null>(null);
const profiles = ref<ProfileDetail[]>([]);
const searchQuery = ref("");

// 新建 / 编辑环境表单弹窗
const showFormModal = ref(false);
const editingId = ref<string | null>(null);
const formName = ref("");
const formAccounts = ref<string[]>([]);
const formNotes = ref("");
const formThemeColor = ref("#E11D48");
const formLocked = ref(false);
const submitting = ref(false);

// 删除确认弹窗
const showDeleteModal = ref(false);
const deleteTarget = ref<ProfileDetail | null>(null);

// 冷备份恢复二次确认弹窗
const showRestoreBackupModal = ref(false);
const restoreBackupTarget = ref<ProfileDetail | null>(null);
const allowLegacyBackup = ref(false);

// 恢复前历史快照管理弹窗（仅保存目标环境 ID，通过 computed 实时派生，随 4 秒轮询同步状态）
const showSnapshotsModal = ref(false);
const snapshotsTargetId = ref<string | null>(null);
const snapshotsTarget = computed(
  () => profiles.value.find((p) => p.id === snapshotsTargetId.value) || null
);
const snapshotsList = ref<RollbackSnapshot[]>([]);
const loadingSnapshots = ref(false);
const busySnapshotName = ref<string | null>(null);

// 单开切号确认弹窗（同时记录运行环境 ID 与会话运行代次，Bug 11）
const showSwitchModal = ref(false);
const switchTarget = ref<ProfileDetail | null>(null);
const blockingProfile = ref<{ id: string; name: string; generationId: string | null } | null>(null);
const switching = ref(false);

const quickTags = [
  { label: "小红书", color: "#E11D48" },
  { label: "视频号", color: "#059669" },
  { label: "抖音", color: "#1E293B" },
  { label: "快手", color: "#EA580C" },
];

const colorSwatches = ["#E11D48", "#059669", "#2563EB", "#EA580C", "#7C3AED", "#0891B2", "#334155"];

// 后端 SQL 统一搜索、筛选与分页状态（支持千级环境流畅渲染）
const currentPage = ref(1);
const pageSize = ref(24);
const totalMatched = ref(0);
const totalAll = ref(0);
const errorCount = ref(0);
const lockedCount = ref(0);
const runningCount = ref(0);
const activeRunningProfile = ref<ProfileDetail | null>(null);
const statusFilter = ref<"all" | "running" | "error" | "locked">("all");
const filteredProfiles = computed(() => profiles.value);

let pollTimer: number | null = null;
let searchDebounceTimer: number | null = null;
let pollInFlight = false;
let fetchSeq = 0;
let manualLoadingCount = 0;
let snapshotsReqSeq = 0;

/** 同 revision 内体积状态单调序（防止同代次晚到的 scanning 事件倒退覆盖 ready/error） */
function sizeStatusRank(st?: string): number {
  if (st === "ready" || st === "error") return 2;
  if (st === "scanning") return 1;
  return 0;
}

/** 合并体积字段：跨存储根直接切换，同存储根严格保证 revision 与状态单调不倒退 */
function mergeSizeFields(
  prev: ProfileDetail | undefined,
  next: {
    size_bytes: number;
    size_status?: ProfileDetail["size_status"];
    size_calculated_at?: string | null;
    size_revision?: number;
    size_storage_identity?: string | null;
    size_error?: string | null;
  }
) {
  if (!prev) {
    return next;
  }
  const prevId = prev.size_storage_identity || "";
  const nextId = next.size_storage_identity || "";
  if (prevId && nextId && prevId !== nextId) {
    return next;
  }
  const prevRev = prev.size_revision ?? 0;
  const nextRev = next.size_revision ?? 0;
  if (nextRev > prevRev) {
    return next;
  }
  if (nextRev < prevRev) {
    return {
      size_bytes: prev.size_bytes,
      size_status: prev.size_status,
      size_calculated_at: prev.size_calculated_at ?? null,
      size_revision: prevRev,
      size_storage_identity: prev.size_storage_identity ?? next.size_storage_identity ?? null,
      size_error: prev.size_error ?? null,
    };
  }
  // 同 revision：仅允许状态序不倒退（pending/stale -> scanning -> ready/error）
  if (sizeStatusRank(next.size_status) >= sizeStatusRank(prev.size_status)) {
    return {
      ...next,
      size_calculated_at: next.size_calculated_at ?? prev.size_calculated_at ?? null,
      size_storage_identity: next.size_storage_identity ?? prev.size_storage_identity ?? null,
    };
  }
  return {
    size_bytes: prev.size_bytes,
    size_status: prev.size_status,
    size_calculated_at: prev.size_calculated_at ?? null,
    size_revision: prevRev,
    size_storage_identity: prev.size_storage_identity ?? next.size_storage_identity ?? null,
    size_error: prev.size_error ?? null,
  };
}

/** 合并运行态字段：跨核心实例直接切换，同实例严格保证 runtime_revision 单调不倒退并同步合并 last_error */
function mergeRuntimeFields(
  prev: ProfileDetail | undefined,
  next: {
    lifecycle?: ProfileDetail["lifecycle"];
    status: ProfileStatus;
    cdp_port?: number | null;
    cdp_url?: string | null;
    ws_endpoint?: string | null;
    generation_id?: string | null;
    runtime_revision?: number;
    runtime_storage_identity?: string | null;
    last_error?: string | null;
  }
) {
  const nextIsErrorLifecycle = next.lifecycle === "error";
  if (!prev) {
    return {
      status: next.status,
      cdp_port: next.cdp_port ?? null,
      cdp_url: next.cdp_url ?? null,
      ws_endpoint: next.ws_endpoint ?? null,
      generation_id: next.generation_id ?? null,
      runtime_revision: next.runtime_revision ?? 0,
      runtime_storage_identity: next.runtime_storage_identity ?? null,
      last_error: next.last_error ?? null,
    };
  }
  const prevId = prev.runtime_storage_identity || "";
  const nextId = next.runtime_storage_identity || "";
  if (prevId && nextId && prevId !== nextId) {
    return {
      status: next.status,
      cdp_port: next.cdp_port ?? null,
      cdp_url: next.cdp_url ?? null,
      ws_endpoint: next.ws_endpoint ?? null,
      generation_id: next.generation_id ?? null,
      runtime_revision: next.runtime_revision ?? 0,
      runtime_storage_identity: next.runtime_storage_identity ?? null,
      last_error: next.last_error ?? null,
    };
  }
  const prevRev = prev.runtime_revision ?? 0;
  const nextRev = next.runtime_revision ?? 0;
  if (nextRev >= prevRev) {
    return {
      status: next.status,
      cdp_port: next.cdp_port ?? null,
      cdp_url: next.cdp_url ?? null,
      ws_endpoint: next.ws_endpoint ?? null,
      generation_id: next.generation_id ?? null,
      runtime_revision: nextRev,
      runtime_storage_identity: next.runtime_storage_identity ?? prev.runtime_storage_identity ?? null,
      last_error: next.last_error ?? null,
    };
  }
  return {
    status: prev.status,
    cdp_port: prev.cdp_port,
    cdp_url: prev.cdp_url,
    ws_endpoint: prev.ws_endpoint,
    generation_id: prev.generation_id ?? null,
    runtime_revision: prevRev,
    runtime_storage_identity: prev.runtime_storage_identity ?? next.runtime_storage_identity ?? null,
    last_error: nextIsErrorLifecycle ? (next.last_error ?? null) : (prev.last_error ?? null),
  };
}

/**
 * 拉取环境列表：
 * - 使用递增序号 `fetchSeq` 防止手动刷新与定时轮询乱序覆盖；
 * - 使用独立 `manualLoadingCount` 计数管理按钮转圈状态，防止手动刷新与静默刷新交错卡死（Bug 21）；
 * - 手动点击「刷新运行状态」（`silent = false`）时触发后端 Single-Flight 实时运行态刷新；静默轮询直接复用 RuntimeMonitor 共享快照；
 * - 写回时对磁盘体积与运行态均执行 revision 单调合并，防止延迟响应覆盖更新的增量事件。
 */
async function fetchProfiles(
  silent = false,
  forceAfterAction = false,
  forceRuntimeRefresh = false,
  showError = !silent
) {
  if (silent && !forceAfterAction && (document.hidden || pollInFlight || busyId.value !== null)) {
    return;
  }
  const seq = ++fetchSeq;
  pollInFlight = true;
  if (!silent) {
    manualLoadingCount += 1;
    loading.value = true;
  }
  try {
    // 由后端 SQLite 统一执行 NFKC 搜索、状态筛选与分页，并复用 RuntimeMonitor 快照与异步 DiskUsageService
    const pageData = await api.listProfilesPage({
      page: currentPage.value,
      pageSize: pageSize.value,
      search: searchQuery.value,
      filter: statusFilter.value,
      refreshSizes: false,
      forceRuntimeRefresh,
    });
    if (seq === fetchSeq) {
      const existingById = new Map(profiles.value.map((p) => [p.id, p]));
      profiles.value = pageData.items.map((item) => {
        const prev = existingById.get(item.id);
        const mergedSize = mergeSizeFields(prev, item);
        const mergedRt = mergeRuntimeFields(prev, item);
        return { ...item, ...mergedSize, ...mergedRt };
      });
      currentPage.value = pageData.page;
      totalMatched.value = pageData.total;
      totalAll.value = pageData.total_all;
      errorCount.value = pageData.error_count;
      lockedCount.value = pageData.locked_count;
      runningCount.value = pageData.running_count;
      if (pageData.active_running) {
        const prevAct =
          activeRunningProfile.value?.id === pageData.active_running.id
            ? activeRunningProfile.value
            : existingById.get(pageData.active_running.id);
        const mergedActRt = mergeRuntimeFields(prevAct, pageData.active_running);
        activeRunningProfile.value = { ...pageData.active_running, ...mergedActRt };
      } else {
        activeRunningProfile.value = null;
      }
    }
  } catch (err) {
    if (showError && seq === fetchSeq) {
      message.error(parseError(err).message);
    }
  } finally {
    if (seq === fetchSeq) {
      pollInFlight = false;
    }
    if (!silent) {
      manualLoadingCount = Math.max(0, manualLoadingCount - 1);
      if (manualLoadingCount === 0) {
        loading.value = false;
      }
    }
  }
}

function clearPendingSearchDebounce() {
  if (searchDebounceTimer !== null) {
    clearTimeout(searchDebounceTimer);
    searchDebounceTimer = null;
  }
}

watch(searchQuery, () => {
  clearPendingSearchDebounce();
  searchDebounceTimer = window.setTimeout(() => {
    searchDebounceTimer = null;
    currentPage.value = 1;
    fetchProfiles(true, true, false, true);
  }, 220);
});

function selectStatusFilter(next: "all" | "running" | "error" | "locked") {
  if (statusFilter.value === next) return;
  clearPendingSearchDebounce();
  statusFilter.value = next;
  currentPage.value = 1;
  fetchProfiles(true, true, false, true);
}

function handlePageChange(page: number) {
  clearPendingSearchDebounce();
  currentPage.value = page;
  fetchProfiles(true, true, false, true);
}

function handlePageSizeChange(size: number) {
  clearPendingSearchDebounce();
  pageSize.value = size;
  currentPage.value = 1;
  fetchProfiles(true, true, false, true);
}

function handleVisibilityChange() {
  if (!document.hidden) {
    fetchProfiles(true);
  }
}

function statusMeta(status: ProfileStatus): {
  text: string;
  type: "success" | "warning" | "error" | "info" | "default";
} {
  switch (status) {
    case "running":
      return { text: "运行中", type: "success" };
    case "starting":
      return { text: "启动中", type: "info" };
    case "background":
      return { text: "后台残留", type: "warning" };
    case "error":
      return { text: "故障", type: "error" };
    case "unknown":
      return { text: "状态未知", type: "warning" };
    default:
      return { text: "已停止", type: "default" };
  }
}

/** 按平台关键词为绑定账号标签自动赋予识别色 */
function platformTagColor(label: string): { color: string; textColor: string; borderColor: string } {
  const s = label.toLowerCase();
  if (s.includes("小红书") || s.includes("xhs")) {
    return { color: "#FFF1F2", textColor: "#BE123C", borderColor: "#FECDD3" };
  }
  if (s.includes("视频号") || s.includes("微信") || s.includes("sph")) {
    return { color: "#ECFDF5", textColor: "#047857", borderColor: "#A7F3D0" };
  }
  if (s.includes("抖音") || s.includes("douyin") || s.includes("dy")) {
    return { color: "#F1F5F9", textColor: "#0F172A", borderColor: "#CBD5E1" };
  }
  if (s.includes("快手") || s.includes("kuaishou") || s.includes("ks")) {
    return { color: "#FFF7ED", textColor: "#C2410C", borderColor: "#FED7AA" };
  }
  if (s.includes("b站") || s.includes("bilibili")) {
    return { color: "#FDF2F8", textColor: "#BE185D", borderColor: "#FBCFE8" };
  }
  return { color: "#EFF6FF", textColor: "#1D4ED8", borderColor: "#BFDBFE" };
}

/** 动态构造每个卡片的「··· 更多」下拉菜单 */
function buildMoreOptions(p: ProfileDetail): DropdownOption[] {
  const isStopped = p.status === "stopped";
  return [
    { label: p.pinned ? "取消置顶" : "置顶此环境", key: "pin" },
    { type: "divider", key: "d1" },
    { label: "桌面快捷方式（统一受控启动）", key: "shortcut_cdp" },
    { label: "打开专属下载目录", key: "downloads" },
    { type: "divider", key: "d2" },
    {
      label: "清理可再生缓存",
      key: "clear_cache",
      disabled: !isStopped,
    },
    {
      label: "冷备份到非 C 盘（ZIP）",
      key: "backup",
      disabled: !isStopped,
    },
    {
      label: "从同环境冷备份 ZIP 恢复",
      key: "restore_backup",
      disabled: !isStopped || p.locked,
    },
    {
      label: "管理恢复前保底快照",
      key: "snapshots",
    },
    { type: "divider", key: "d3" },
    { label: p.locked ? "解除防误删锁定" : "开启防误删锁定", key: "lock" },
    {
      label: "删除（移入本地回收站）",
      key: "delete",
      disabled: p.locked || !isStopped,
    },
  ];
}

function shortUuid(id: string): string {
  return `${id.slice(0, 8)}...${id.slice(-4)}`;
}

async function copyText(text: string, label: string) {
  try {
    await navigator.clipboard.writeText(text);
    message.success(`已复制${label}`);
  } catch {
    message.warning("复制失败，请手动选中复制");
  }
}

function openCreateDialog() {
  editingId.value = null;
  formName.value = "";
  formAccounts.value = [];
  formNotes.value = "";
  formThemeColor.value = "#E11D48";
  formLocked.value = false;
  showFormModal.value = true;
}

function openEditDialog(p: ProfileDetail) {
  editingId.value = p.id;
  formName.value = p.name;
  formAccounts.value = [...(p.accounts || [])];
  formNotes.value = p.notes || "";
  formThemeColor.value = p.theme_color || "";
  formLocked.value = p.locked;
  showFormModal.value = true;
}

function applyMatrixTemplate() {
  const idx = String(Math.max(totalAll.value, profiles.value.length) + 1).padStart(2, "0");
  if (!formName.value.trim()) {
    formName.value = `矩阵-${idx}`;
  }
  const presets = [`小红书-${idx}`, `抖音-${idx}`, `视频号-${idx}`, `快手-${idx}`];
  for (const tag of presets) {
    if (!formAccounts.value.includes(tag)) {
      formAccounts.value.push(tag);
    }
  }
}

function applyQuickTag(tag: { label: string; color: string }) {
  formThemeColor.value = tag.color;
  if (!formName.value.trim()) {
    formName.value = `${tag.label}-01`;
  }
}

async function handleSubmitForm() {
  if (!formName.value.trim()) {
    message.warning("请输入环境名称");
    return;
  }
  submitting.value = true;
  try {
    if (editingId.value) {
      await api.updateProfile({
        id: editingId.value,
        name: formName.value,
        accounts: formAccounts.value,
        notes: formNotes.value || null,
        themeColor: formThemeColor.value || null,
        locked: formLocked.value,
      });
      message.success("环境配置已更新");
    } else {
      await api.createProfile({
        name: formName.value,
        accounts: formAccounts.value,
        notes: formNotes.value || null,
        themeColor: formThemeColor.value || null,
        locked: formLocked.value,
      });
      message.success("已创建独立非 C 盘 Brave 环境");
    }
    showFormModal.value = false;
    await fetchProfiles(true, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    submitting.value = false;
  }
}

async function handleOpen(p: ProfileDetail) {
  busyId.value = p.id;
  try {
    const res = await api.openProfile(p.id, false);
    if (res.action === "reused") {
      message.success(`已前置「${res.name}」（CDP: ${res.cdp_url}）`);
    } else {
      message.success(`已精准打开「${res.name}」，受控 CDP 就绪：${res.cdp_url}`);
    }
    await fetchProfiles(true, true);
  } catch (err) {
    const parsed = parseError(err);
    if (parsed.code === "ANOTHER_PROFILE_RUNNING" && parsed.details) {
      const runningId = String(parsed.details.running_id || "");
      const runningName = String(parsed.details.running_name || "另一环境");
      const runningGen = parsed.details.running_generation_id
        ? String(parsed.details.running_generation_id)
        : null;
      if (runningId) {
        switchTarget.value = p;
        blockingProfile.value = { id: runningId, name: runningName, generationId: runningGen };
        showSwitchModal.value = true;
        return;
      }
    }
    message.error(parsed.message);
  } finally {
    busyId.value = null;
  }
}

async function handleConfirmSwitch() {
  if (!switchTarget.value) return;
  const targetId = switchTarget.value.id;
  switching.value = true;
  busyId.value = targetId;
  try {
    const res = await api.openProfile(
      targetId,
      true,
      blockingProfile.value?.id || null,
      blockingProfile.value?.generationId || null
    );
    message.success(`已优雅切换至「${res.name}」（CDP: ${res.cdp_url}）`);
    showSwitchModal.value = false;
    await fetchProfiles(true, true);
  } catch (err) {
    const parsed = parseError(err);
    // 若确认期间后台已切到另一环境或运行代次变化，刷新弹窗对象并要求用户重新确认，防止误关新环境
    if (parsed.code === "ANOTHER_PROFILE_RUNNING" && parsed.details) {
      const runningId = String(parsed.details.running_id || "");
      const runningName = String(parsed.details.running_name || "另一环境");
      const runningGen = parsed.details.running_generation_id
        ? String(parsed.details.running_generation_id)
        : null;
      if (runningId) {
        blockingProfile.value = { id: runningId, name: runningName, generationId: runningGen };
        message.warning(parsed.message);
        await fetchProfiles(true, true);
        return;
      }
    }
    message.error(parsed.message);
  } finally {
    switching.value = false;
    busyId.value = null;
  }
}

async function handleClose(p: ProfileDetail) {
  busyId.value = p.id;
  try {
    const res = await api.closeProfile(p.id);
    message.success(res.already_stopped ? `「${p.name}」已处于停止状态` : `已优雅关闭「${p.name}」`);
    await fetchProfiles(true, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyId.value = null;
  }
}

async function handleMoreAction(p: ProfileDetail, key: string) {
  if (key === "pin") {
    try {
      await api.setProfilePinned(p.id, !p.pinned);
      message.success(!p.pinned ? `已置顶「${p.name}」` : `已取消置顶「${p.name}」`);
      await fetchProfiles(true, true);
    } catch (err) {
      message.error(parseError(err).message);
    }
    return;
  }

  if (key === "shortcut_normal" || key === "shortcut_cdp") {
    try {
      const lnk = await api.createDesktopShortcut(p.id, key === "shortcut_cdp");
      message.success(`已在桌面生成快捷方式：${lnk}`);
    } catch (err) {
      message.error(parseError(err).message);
    }
    return;
  }

  if (key === "downloads") {
    try {
      await api.openAllowedFolder(p.downloads_dir);
    } catch (err) {
      message.error(parseError(err).message);
    }
    return;
  }

  if (key === "clear_cache") {
    busyId.value = p.id;
    try {
      const res = await api.clearProfileCache(p.id);
      message.success(
        `已清理 ${res.removed_dirs} 个缓存目录，释放 ${formatBytes(res.freed_bytes)}`
      );
      await fetchProfiles(true, true);
    } catch (err) {
      message.error(parseError(err).message);
    } finally {
      busyId.value = null;
    }
    return;
  }

  if (key === "backup") {
    busyId.value = p.id;
    try {
      const res = await api.backupProfile(p.id);
      message.success(
        `冷备份完成（${res.file_count} 个文件，${formatBytes(res.size_bytes)}）：${res.backup_path}`
      );
    } catch (err) {
      message.error(parseError(err).message);
    } finally {
      busyId.value = null;
    }
    return;
  }

  if (key === "restore_backup") {
    restoreBackupTarget.value = p;
    allowLegacyBackup.value = false;
    showRestoreBackupModal.value = true;
    return;
  }

  if (key === "snapshots") {
    await openSnapshotsDialog(p);
    return;
  }

  if (key === "lock") {
    try {
      // Bug 23：使用独立原子保护锁接口，绝不用旧表单缓存覆盖并发修改的名称/备注/标签
      await api.setProfileLocked(p.id, !p.locked);
      message.success(!p.locked ? "已开启防误删保护锁" : "已解除保护锁");
      await fetchProfiles(true, true);
    } catch (err) {
      message.error(parseError(err).message);
    }
    return;
  }

  if (key === "delete") {
    deleteTarget.value = p;
    showDeleteModal.value = true;
  }
}

async function openSnapshotsDialog(p: ProfileDetail) {
  const reqSeq = ++snapshotsReqSeq;
  snapshotsTargetId.value = p.id;
  snapshotsList.value = [];
  showSnapshotsModal.value = true;
  loadingSnapshots.value = true;
  try {
    const list = await api.listRollbackSnapshots(p.id);
    // Bug 22：核验请求序号与当前目标环境 ID，快速切换弹窗时绝不串显示上一环境快照
    if (reqSeq === snapshotsReqSeq && snapshotsTargetId.value === p.id) {
      snapshotsList.value = list;
    }
  } catch (err) {
    if (reqSeq === snapshotsReqSeq && snapshotsTargetId.value === p.id) {
      snapshotsList.value = [];
      message.error(parseError(err).message);
    }
  } finally {
    if (reqSeq === snapshotsReqSeq) {
      loadingSnapshots.value = false;
    }
  }
}

async function handleRestoreSnapshot(snap: RollbackSnapshot) {
  const targetId = snapshotsTargetId.value;
  if (!targetId) return;
  const reqSeq = ++snapshotsReqSeq;
  busySnapshotName.value = snap.snapshot_name;
  busyId.value = targetId;
  try {
    await api.restoreRollbackSnapshot(targetId, snap.snapshot_name);
    message.success(`已回退至历史快照 ${snap.snapshot_name}`);
    const latestList = await api.listRollbackSnapshots(targetId);
    if (reqSeq === snapshotsReqSeq && snapshotsTargetId.value === targetId) {
      snapshotsList.value = latestList;
    }
    await fetchProfiles(false, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busySnapshotName.value = null;
    busyId.value = null;
  }
}

async function handlePurgeSnapshot(snap: RollbackSnapshot) {
  const targetId = snapshotsTargetId.value;
  if (!targetId) return;
  const reqSeq = ++snapshotsReqSeq;
  busySnapshotName.value = snap.snapshot_name;
  busyId.value = targetId;
  try {
    const res = await api.purgeRollbackSnapshot(targetId, snap.snapshot_name, true);
    message.success(`已清理历史快照，释放 ${formatBytes(res.freed_bytes)}`);
    const latestList = await api.listRollbackSnapshots(targetId);
    if (reqSeq === snapshotsReqSeq && snapshotsTargetId.value === targetId) {
      snapshotsList.value = latestList;
    }
    await fetchProfiles(false, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busySnapshotName.value = null;
    busyId.value = null;
  }
}

async function handleConfirmRestoreBackup() {
  if (!restoreBackupTarget.value) return;
  const target = restoreBackupTarget.value;
  const allowLegacy = allowLegacyBackup.value;
  showRestoreBackupModal.value = false;
  busyId.value = target.id;
  try {
    const res = await api.pickAndRestoreBackup(target.id, allowLegacy);
    if (res) {
      message.success(`已安全恢复 ${res.restored_files} 个备份文件至「${res.name}」`);
      await fetchProfiles(false, true);
    }
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyId.value = null;
  }
}

async function handleConfirmDelete() {
  if (!deleteTarget.value) return;
  busyId.value = deleteTarget.value.id;
  try {
    await api.deleteProfile(deleteTarget.value.id, true);
    message.success("已移入本地回收站，可在「设置与 AI 接入」中随时恢复或彻底清理");
    showDeleteModal.value = false;
    await fetchProfiles(true, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyId.value = null;
  }
}

async function handleResolveError(p: ProfileDetail, action: "retry" | "remove") {
  busyId.value = p.id;
  try {
    await api.resolveErrorProfile(p.id, action, true);
    message.success(action === "retry" ? "故障环境已修复为可用状态" : "故障环境已移入回收站");
    await fetchProfiles(true, true);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyId.value = null;
  }
}

const rescanningSizes = ref(false);

async function handleRescanSizes() {
  const hasFilter = searchQuery.value.trim().length > 0 || statusFilter.value !== "all";
  const visibleIds = filteredProfiles.value.map((p) => p.id);
  if (hasFilter && visibleIds.length === 0) {
    message.info("当前搜索或筛选条件下没有可统计的环境");
    return;
  }
  rescanningSizes.value = true;
  try {
    const count = await api.rescanProfileSizes(hasFilter ? visibleIds : undefined);
    message.info(
      count > 0 ? `已在后台排程统计 ${count} 个环境的磁盘体积` : "当前所有环境体积已在后台统计中"
    );
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    rescanningSizes.value = false;
  }
}

let unlistenProfilesChanged: UnlistenFn | null = null;
let unlistenSizeUpdated: UnlistenFn | null = null;
let unlistenRuntimeChanged: UnlistenFn | null = null;
let isUnmounted = false;

onMounted(async () => {
  isUnmounted = false;
  // 先注册全部事件监听（防首屏快速事件在监听前丢失），并检查卸载标志避免快速切页泄漏
  const u1 = await listen("profiles-changed", () => {
    fetchProfiles(true, true);
  });
  if (isUnmounted) {
    u1();
    return;
  }
  unlistenProfilesChanged = u1;

  const u2 = await listen<ProfileSizeUpdatedEvent>("profile-size-updated", (event) => {
    const ev = event.payload;
    const idx = profiles.value.findIndex((item) => item.id === ev.profile_id);
    if (idx === -1) return;
    const current = profiles.value[idx];
    // 严格丢弃来自旧存储根目录的异步事件，避免切换目录后旧事件反向污染新列表
    if (
      ev.storage_identity &&
      current.size_storage_identity &&
      ev.storage_identity !== current.size_storage_identity
    ) {
      return;
    }
    const merged = mergeSizeFields(current, {
      size_bytes: ev.size_bytes,
      size_status: ev.scan_status,
      size_calculated_at: ev.calculated_at ?? null,
      size_revision: ev.revision,
      size_storage_identity: ev.storage_identity ?? null,
      size_error: ev.last_error ?? null,
    });
    profiles.value[idx] = { ...current, ...merged };
  });
  if (isUnmounted) {
    u2();
    return;
  }
  unlistenSizeUpdated = u2;

  const u3 = await listen<ProfileRuntimeChangedEvent>("profile-runtime-changed", (event) => {
    const ev = event.payload;
    const isNowActive = ev.status === "running" || ev.status === "background";
    const idx = profiles.value.findIndex((item) => item.id === ev.profile_id);
    if (idx !== -1) {
      const current = profiles.value[idx];
      // 严格丢弃来自旧核心实例的运行态事件，并校验 revision 单调防乱序覆盖
      if (
        ev.storage_identity &&
        current.runtime_storage_identity &&
        ev.storage_identity !== current.runtime_storage_identity
      ) {
        return;
      }
      if (ev.revision < (current.runtime_revision ?? 0)) {
        return;
      }
      const wasActive = current.status === "running" || current.status === "background";
      const updated: ProfileDetail = {
        ...current,
        status: ev.status,
        cdp_port: ev.cdp_port ?? null,
        cdp_url: ev.cdp_url ?? null,
        ws_endpoint: ev.ws_endpoint ?? null,
        generation_id: ev.generation_id ?? null,
        runtime_revision: ev.revision,
        runtime_storage_identity: ev.storage_identity ?? current.runtime_storage_identity ?? null,
        last_error: current.lifecycle === "error" ? current.last_error : (ev.last_error ?? null),
      };
      profiles.value[idx] = updated;
      if (activeRunningProfile.value?.id === ev.profile_id) {
        activeRunningProfile.value = isNowActive ? updated : null;
      } else if (isNowActive) {
        activeRunningProfile.value = updated;
      }
      if (wasActive !== isNowActive) {
        fetchProfiles(true, true, false);
      }
    } else if (isNowActive || activeRunningProfile.value?.id === ev.profile_id) {
      // 跨页活跃事件先校验核心实例身份，过滤旧核心尾帧后再静默同步顶部横幅与计数
      const knownIdentity =
        activeRunningProfile.value?.runtime_storage_identity ||
        profiles.value[0]?.runtime_storage_identity ||
        "";
      if (ev.storage_identity && knownIdentity && ev.storage_identity !== knownIdentity) {
        return;
      }
      fetchProfiles(true, true, false);
    }
  });
  if (isUnmounted) {
    u3();
    return;
  }
  unlistenRuntimeChanged = u3;

  document.addEventListener("visibilitychange", handleVisibilityChange);
  // 统一由 RuntimeMonitor 增量推送状态变更，此处仅保留 30 秒低频兜底轮询
  pollTimer = window.setInterval(() => fetchProfiles(true), 30000);
  await fetchProfiles(false, false, false);
});

onUnmounted(() => {
  isUnmounted = true;
  if (pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  if (searchDebounceTimer !== null) {
    clearTimeout(searchDebounceTimer);
    searchDebounceTimer = null;
  }
  document.removeEventListener("visibilitychange", handleVisibilityChange);
  if (unlistenProfilesChanged) {
    unlistenProfilesChanged();
    unlistenProfilesChanged = null;
  }
  if (unlistenSizeUpdated) {
    unlistenSizeUpdated();
    unlistenSizeUpdated = null;
  }
  if (unlistenRuntimeChanged) {
    unlistenRuntimeChanged();
    unlistenRuntimeChanged = null;
  }
});
</script>

<template>
  <div class="profiles-page">
    <!-- 顶部活跃单开与 CDP 状态横幅 -->
    <n-alert
      v-if="activeRunningProfile"
      type="success"
      :bordered="false"
      class="active-banner"
    >
      <template #header>
        <div class="banner-header">
          <span>
            当前活跃浏览器：<strong>{{ activeRunningProfile.name }}</strong>
            <n-tag size="small" type="success" round style="margin-left: 8px">
              {{ activeRunningProfile.cdp_url || "受控本地 CDP" }}
            </n-tag>
          </span>
          <n-space size="small">
            <n-button
              v-if="activeRunningProfile.cdp_url"
              size="tiny"
              secondary
              @click="copyText(activeRunningProfile.cdp_url!, 'CDP 地址')"
            >
              复制 CDP 地址
            </n-button>
            <n-button
              size="tiny"
              type="warning"
              secondary
              :loading="busyId === activeRunningProfile.id"
              @click="handleClose(activeRunningProfile)"
            >
              优雅关闭
            </n-button>
          </n-space>
        </div>
      </template>
      本地 AI / 自定义 Skill 可直接连接上述回环 CDP 地址控制当前 Brave 浏览器；切号可使用 <code>--switch</code> 自动切换。
    </n-alert>

    <!-- 工具栏 -->
    <div class="toolbar">
      <div style="display: flex; align-items: center; gap: 10px; flex: 1; flex-wrap: wrap">
        <n-input
          v-model:value="searchQuery"
          placeholder="按环境名、绑定账号（如抖音-01）、备注或 UUID 搜索..."
          :maxlength="300"
          clearable
          style="max-width: 340px"
        />
        <n-space size="small">
          <n-button
            size="small"
            :type="statusFilter === 'all' ? 'primary' : 'default'"
            :secondary="statusFilter !== 'all'"
            @click="selectStatusFilter('all')"
          >
            全部 ({{ totalAll }})
          </n-button>
          <n-button
            size="small"
            :type="statusFilter === 'running' ? 'success' : 'default'"
            :secondary="statusFilter !== 'running'"
            @click="selectStatusFilter('running')"
          >
            运行中{{ runningCount > 0 ? ` (${runningCount})` : "" }}
          </n-button>
          <n-button
            size="small"
            :type="statusFilter === 'locked' ? 'info' : 'default'"
            :secondary="statusFilter !== 'locked'"
            @click="selectStatusFilter('locked')"
          >
            已锁定{{ lockedCount > 0 ? ` (${lockedCount})` : "" }}
          </n-button>
          <n-button
            size="small"
            :type="statusFilter === 'error' ? 'error' : 'default'"
            :secondary="statusFilter !== 'error'"
            @click="selectStatusFilter('error')"
          >
            故障{{ errorCount > 0 ? ` (${errorCount})` : "" }}
          </n-button>
        </n-space>
      </div>
      <n-space>
        <n-button secondary :loading="loading" @click="fetchProfiles(false, true, true)">
          刷新运行状态
        </n-button>
        <n-button secondary :loading="rescanningSizes" @click="handleRescanSizes">
          重新统计体积
        </n-button>
        <n-button type="primary" @click="openCreateDialog">
          + 新建 Brave 账号环境
        </n-button>
      </n-space>
    </div>

    <!-- 环境卡片列表 -->
    <div v-if="filteredProfiles.length === 0" class="empty-wrap">
      <n-empty
        :description="
          totalAll > 0
            ? '当前搜索或筛选条件下没有匹配的账号环境'
            : '还没有创建账号环境，点击右上角新建第一个独立 Brave 账号'
        "
      />
    </div>

    <div v-else class="card-grid">
      <n-card
        v-for="p in filteredProfiles"
        :key="p.id"
        size="small"
        class="profile-card"
        :class="{ 'is-running': p.status === 'running', 'is-pinned': p.pinned }"
      >
        <div class="card-top">
          <div class="title-group">
            <span
              class="color-dot"
              :style="{ backgroundColor: p.theme_color || '#64748B' }"
            />
            <span class="profile-name">{{ p.name }}</span>
            <n-tag v-if="p.pinned" size="tiny" type="warning" :bordered="false">
              置顶
            </n-tag>
            <n-tag v-if="p.locked" size="tiny" type="info" :bordered="false">
              已锁定
            </n-tag>
          </div>
          <div class="top-right">
            <span
              class="size-badge"
              :style="p.size_status === 'error' ? { color: '#dc2626' } : undefined"
              :title="
                p.size_error
                  ? `体积统计异常：${p.size_error}`
                  : p.size_calculated_at
                    ? `上次统计时间：${p.size_calculated_at}`
                    : '后台异步统计中'
              "
            >
              {{ formatProfileSize(p) }}
            </span>
            <n-tag :type="statusMeta(p.status).type" size="small" round>
              {{ statusMeta(p.status).text }}
            </n-tag>
          </div>
        </div>

        <div class="meta-rows">
          <div class="meta-item">
            <span class="meta-label">UUID</span>
            <code class="uuid-text">{{ shortUuid(p.id) }}</code>
            <n-button text size="tiny" type="primary" @click="copyText(p.id, '完整 UUID')">
              复制完整 UUID
            </n-button>
          </div>
          <div v-if="p.accounts && p.accounts.length > 0" class="meta-item notes-item">
            <span class="meta-label">绑定账号</span>
            <n-space size="small" style="flex-wrap: wrap">
              <n-tag
                v-for="acc in p.accounts"
                :key="acc"
                size="small"
                :color="platformTagColor(acc)"
                style="cursor: pointer; font-weight: 500"
                @click="copyText(acc, '账号标签')"
              >
                {{ acc }}
              </n-tag>
            </n-space>
          </div>
          <div v-if="p.notes" class="meta-item notes-item">
            <span class="meta-label">备注</span>
            <span class="notes-text" :title="p.notes">{{ p.notes }}</span>
          </div>
          <div v-if="p.cdp_url" class="meta-item">
            <span class="meta-label">本地 CDP</span>
            <code class="cdp-text">{{ p.cdp_url }}</code>
          </div>
          <div v-if="p.last_error" class="error-hint">
            故障原因：{{ p.last_error }}
          </div>
        </div>

        <!-- 精简单行操作区（消除两行折行） -->
        <div v-if="p.lifecycle !== 'error'" class="card-actions">
          <n-space size="small">
            <n-button
              type="primary"
              size="small"
              :loading="busyId === p.id"
              @click="handleOpen(p)"
            >
              {{ p.status === "running" ? "前置窗口" : "打开环境" }}
            </n-button>
            <n-button
              v-if="p.status === 'running' || p.status === 'background'"
              size="small"
              type="warning"
              secondary
              :loading="busyId === p.id"
              @click="handleClose(p)"
            >
              优雅关闭
            </n-button>
            <n-button size="small" secondary @click="openEditDialog(p)">
              编辑
            </n-button>
          </n-space>

          <n-dropdown
            trigger="click"
            placement="bottom-end"
            :options="buildMoreOptions(p)"
            @select="(k: string) => handleMoreAction(p, k)"
          >
            <n-button size="small" secondary :loading="busyId === p.id">
              ··· 更多
            </n-button>
          </n-dropdown>
        </div>

        <!-- 故障环境处置区 -->
        <div v-else class="card-actions">
          <n-space size="small">
            <n-button
              size="small"
              type="warning"
              :loading="busyId === p.id"
              @click="handleResolveError(p, 'retry')"
            >
              重试修复
            </n-button>
            <n-button
              size="small"
              type="primary"
              secondary
              :disabled="p.locked"
              :loading="busyId === p.id"
              @click="
                restoreBackupTarget = p;
                allowLegacyBackup = false;
                showRestoreBackupModal = true;
              "
            >
              从备份恢复
            </n-button>
            <n-button
              size="small"
              type="error"
              secondary
              :loading="busyId === p.id"
              @click="handleResolveError(p, 'remove')"
            >
              移入回收并清除记录
            </n-button>
          </n-space>
        </div>
      </n-card>
    </div>

    <!-- 分页条（后端 SQL 分页，千级环境按页按需渲染） -->
    <div v-if="totalMatched > pageSize || currentPage > 1" class="pagination-bar">
      <span class="pagination-summary">
        共 {{ totalMatched }} 个匹配环境（第 {{ currentPage }} 页，每页 {{ pageSize }} 条）
      </span>
      <n-pagination
        :page="currentPage"
        :page-size="pageSize"
        :item-count="totalMatched"
        :page-sizes="[12, 24, 48, 96]"
        show-size-picker
        @update:page="handlePageChange"
        @update:page-size="handlePageSizeChange"
      />
    </div>

    <!-- 新建 / 编辑环境弹窗 -->
    <n-modal
      v-model:show="showFormModal"
      preset="card"
      :title="editingId ? '编辑环境配置' : '新建独立 Brave 环境'"
      style="width: 520px"
    >
      <div class="preset-bar">
        <span class="preset-title">快捷填充：</span>
        <n-space size="small">
          <n-button size="tiny" type="primary" secondary @click="applyMatrixTemplate">
            一键生成 4 平台矩阵标签（小红书/抖音/视频号/快手）
          </n-button>
          <n-button
            v-for="tag in quickTags"
            :key="tag.label"
            size="tiny"
            secondary
            @click="applyQuickTag(tag)"
          >
            {{ tag.label }}
          </n-button>
        </n-space>
      </div>

      <n-form label-placement="top" style="margin-top: 12px">
        <n-form-item label="浏览器环境名称（如 矩阵-01）" required>
          <n-input
            v-model:value="formName"
            placeholder="例如：矩阵-01、主号浏览器"
            maxlength="80"
          />
        </n-form-item>

        <n-form-item label="该浏览器内绑定的平台账号标签（全局唯一，AI 可直接用 --name 打开）">
          <n-dynamic-tags v-model:value="formAccounts" :max="50" />
        </n-form-item>

        <n-form-item label="账号备注（可选，记录绑定手机号尾号或定位）">
          <n-input
            v-model:value="formNotes"
            type="textarea"
            :autosize="{ minRows: 2, maxRows: 4 }"
            placeholder="例如：绑定手机尾号 8821，主打 AI 工具分享"
            maxlength="300"
          />
        </n-form-item>

        <n-form-item label="Brave 窗口主题区分色">
          <div class="swatch-row">
            <button
              v-for="c in colorSwatches"
              :key="c"
              type="button"
              class="swatch-btn"
              :class="{ active: formThemeColor === c }"
              :style="{ backgroundColor: c }"
              @click="formThemeColor = c"
            />
            <n-button
              size="tiny"
              quaternary
              :type="!formThemeColor ? 'primary' : 'default'"
              @click="formThemeColor = ''"
            >
              {{ formThemeColor ? "清除主题色" : "已恢复默认" }}
            </n-button>
          </div>
        </n-form-item>

        <n-form-item label="防误删保护锁">
          <n-switch v-model:value="formLocked" />
          <span class="switch-tip">开启后禁止误删该账号目录</span>
        </n-form-item>
      </n-form>

      <template #footer>
        <n-space justify="end">
          <n-button @click="showFormModal = false">取消</n-button>
          <n-button type="primary" :loading="submitting" @click="handleSubmitForm">
            {{ editingId ? "保存修改" : "确认创建" }}
          </n-button>
        </n-space>
      </template>
    </n-modal>

    <!-- 冷备份恢复二次确认弹窗 -->
    <n-modal
      v-model:show="showRestoreBackupModal"
      preset="card"
      title="确认从冷备份恢复登录态"
      style="width: 460px"
    >
      <p style="margin: 0 0 10px">
        即将为环境 <strong>{{ restoreBackupTarget?.name }}</strong> 选择冷备份 ZIP 文件并覆盖其当前 <code>user-data</code> 数据。
      </p>
      <n-alert type="warning" :bordered="false" style="margin-bottom: 12px">
        程序会自动校验 ZIP 是否为有效的 Brave 备份包，原数据会自动保留为保底快照以便回退。
      </n-alert>
      <n-checkbox v-model:checked="allowLegacyBackup">
        兼容导入旧版无清单备份 ZIP（仅在已确认该 ZIP 属于当前环境时勾选）
      </n-checkbox>
      <template #footer>
        <n-space justify="end">
          <n-button @click="showRestoreBackupModal = false">取消</n-button>
          <n-button type="primary" @click="handleConfirmRestoreBackup">
            选择备份 ZIP 并恢复
          </n-button>
        </n-space>
      </template>
    </n-modal>

    <!-- 恢复前保底快照管理弹窗（独立子组件） -->
    <ProfileSnapshotsModal
      v-model:show="showSnapshotsModal"
      :target="snapshotsTarget"
      :snapshots="snapshotsList"
      :loading="loadingSnapshots"
      :busy-snapshot-name="busySnapshotName"
      @restore="handleRestoreSnapshot"
      @purge="handlePurgeSnapshot"
    />

    <!-- 删除二次确认弹窗 -->
    <n-modal
      v-model:show="showDeleteModal"
      preset="card"
      title="确认删除环境"
      style="width: 460px"
    >
      <p style="margin: 0 0 8px">
        即将删除环境 <strong>{{ deleteTarget?.name }}</strong>
      </p>
      <p style="margin: 0 0 12px; color: #64748b; font-size: 13px">
        UUID：<code>{{ deleteTarget?.id }}</code>
      </p>
      <n-alert type="warning" :bordered="false">
        目录会安全移入本地回收站，随时可在「设置与 AI 接入 → 回收站管理」中一键恢复或彻底清理。
      </n-alert>
      <template #footer>
        <n-space justify="end">
          <n-button @click="showDeleteModal = false">取消</n-button>
          <n-button
            type="error"
            :loading="busyId === deleteTarget?.id"
            @click="handleConfirmDelete"
          >
            确认移入回收站
          </n-button>
        </n-space>
      </template>
    </n-modal>

    <!-- 单开切号引导弹窗（独立子组件） -->
    <ProfileSwitchModal
      v-model:show="showSwitchModal"
      :switching="switching"
      :blocking-profile="blockingProfile"
      :switch-target="switchTarget"
      @confirm="handleConfirmSwitch"
    />
  </div>
</template>

<style scoped>
.profiles-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.active-banner {
  border-radius: 10px;
}

.banner-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
}

.toolbar {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
}

.empty-wrap {
  padding: 56px 0;
}

.card-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(430px, 1fr));
  gap: 14px;
}

.profile-card {
  border-radius: 10px;
  transition: border-color 0.2s, box-shadow 0.2s;
}

.profile-card.is-pinned {
  border-color: #f59e0b;
}

.profile-card.is-running {
  border-color: #10b981;
  box-shadow: 0 2px 12px rgba(16, 185, 129, 0.14);
}

.card-top {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  margin-bottom: 10px;
}

.title-group {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.top-right {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
}

.size-badge {
  font-size: 12px;
  color: #64748b;
  background: #f1f5f9;
  padding: 2px 7px;
  border-radius: 999px;
}

.color-dot {
  width: 10px;
  height: 10px;
  border-radius: 50%;
  flex-shrink: 0;
}

.profile-name {
  font-size: 15px;
  font-weight: 600;
  color: #0f172a;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.meta-rows {
  display: flex;
  flex-direction: column;
  gap: 7px;
  margin-bottom: 14px;
  font-size: 13px;
}

.meta-item {
  display: flex;
  align-items: center;
  gap: 8px;
}

.notes-item {
  align-items: flex-start;
}

.meta-label {
  color: #64748b;
  width: 58px;
  flex-shrink: 0;
}

.uuid-text,
.cdp-text {
  background: #f1f5f9;
  padding: 1px 6px;
  border-radius: 4px;
  font-size: 12px;
  color: #334155;
}

.notes-text {
  color: #334155;
  white-space: pre-wrap;
  word-break: break-word;
}

.error-hint {
  color: #dc2626;
  background: #fef2f2;
  padding: 6px 8px;
  border-radius: 6px;
  font-size: 12px;
}

.card-actions {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  padding-top: 10px;
  border-top: 1px solid #f1f5f9;
}

.preset-bar {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  padding: 8px 10px;
  background: #f8fafc;
  border-radius: 8px;
}

.preset-title {
  font-size: 12px;
  color: #64748b;
}

.swatch-row {
  display: flex;
  gap: 10px;
}

.swatch-btn {
  width: 24px;
  height: 24px;
  border-radius: 50%;
  border: 2px solid transparent;
  cursor: pointer;
}

.swatch-btn.active {
  border-color: #0f172a;
  transform: scale(1.1);
}

.switch-tip {
  margin-left: 10px;
  font-size: 12px;
  color: #64748b;
}

.pagination-bar {
  margin-top: 18px;
  padding-top: 12px;
  border-top: 1px solid #e2e8f0;
  display: flex;
  justify-content: space-between;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
}

.pagination-summary {
  font-size: 13px;
  color: #64748b;
}
</style>
