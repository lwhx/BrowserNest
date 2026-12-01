import { invoke } from "@tauri-apps/api/core";

export type ProfileStatus =
  | "stopped"
  | "starting"
  | "running"
  | "background"
  | "unknown"
  | "error";

export type ProfileLifecycle =
  | "creating"
  | "active"
  | "deleting"
  | "deleted"
  | "purged"
  | "error";

export type DiskSizeStatus = "pending" | "scanning" | "ready" | "stale" | "error";

export interface ProfileSizeUpdatedEvent {
  profile_id: string;
  size_bytes: number;
  scan_status: DiskSizeStatus;
  revision: number;
  storage_identity?: string;
  calculated_at?: string | null;
  last_error?: string | null;
}

export interface ProfileRuntimeChangedEvent {
  profile_id: string;
  status: ProfileStatus;
  window_visible: boolean;
  cdp_port?: number | null;
  cdp_url?: string | null;
  ws_endpoint?: string | null;
  cdp_ready?: boolean;
  generation_id?: string | null;
  revision: number;
  storage_identity?: string;
  last_error?: string | null;
}

export interface ProfileDetail {
  id: string;
  name: string;
  accounts: string[];
  notes: string | null;
  default_url: string | null;
  theme_color: string | null;
  locked: boolean;
  pinned: boolean;
  size_bytes: number;
  size_status?: DiskSizeStatus;
  size_calculated_at?: string | null;
  size_revision?: number;
  size_storage_identity?: string | null;
  size_error?: string | null;
  lifecycle: ProfileLifecycle;
  status: ProfileStatus;
  runtime_revision?: number;
  runtime_storage_identity?: string | null;
  created_at: string;
  updated_at: string;
  last_opened_at: string | null;
  downloads_dir: string;
  cdp_port: number | null;
  cdp_url: string | null;
  ws_endpoint: string | null;
  generation_id?: string | null;
  last_error: string | null;
}

export type AccountPlatform = "xiaohongshu" | "douyin" | "wechat_channels" | "kuaishou" | "bilibili";

export interface ProfileOpenSummary {
  source: string;
  detail: string;
  created_at: string;
  profile_name?: string | null;
}

export interface ProfileDetailPage {
  items: ProfileDetail[];
  total: number;
  page: number;
  page_size: number;
  has_more: boolean;
  total_all: number;
  error_count: number;
  locked_count: number;
  running_count: number;
  active_profiles?: ProfileDetail[];
  active_running?: ProfileDetail | null;
  recent_opens?: Record<string, ProfileOpenSummary>;
  runtime_offline?: boolean;
  account_platforms?: Record<string, AccountPlatform>;
}

export interface OpenResult {
  ok: boolean;
  id: string;
  name: string;
  status: ProfileStatus;
  action: "started" | "reused" | "reopened_window";
  window_visible: boolean;
  foreground: boolean;
  cdp_host: string;
  cdp_port: number;
  cdp_url: string;
  ws_endpoint: string;
  generation_id?: string | null;
}

export interface CloseResult {
  ok: boolean;
  id: string;
  name: string;
  status: ProfileStatus;
  already_stopped: boolean;
}

export interface DeleteResult {
  ok: boolean;
  id: string;
  name: string;
  trash_path: string;
}

export interface TrashedProfile {
  id: string;
  name: string;
  notes: string | null;
  deleted_at: string | null;
  trash_dir_name: string;
  trash_path: string;
  size_bytes: number;
  healthy?: boolean;
  error_message?: string | null;
}

export interface RestoreResult {
  ok: boolean;
  id: string;
  name: string;
  renamed: boolean;
}

export interface PurgeResult {
  ok: boolean;
  id: string;
  freed_bytes: number;
}

export interface CacheCleanResult {
  ok: boolean;
  id: string;
  name: string;
  freed_bytes: number;
  removed_dirs: number;
}

export interface BackupResult {
  ok: boolean;
  id: string;
  name: string;
  backup_path: string;
  file_count: number;
  size_bytes: number;
}

export interface BackupRestoreResult {
  ok: boolean;
  id: string;
  name: string;
  restored_files: number;
}

export interface RollbackSnapshot {
  snapshot_name: string;
  full_path: string;
  size_bytes: number;
  created_at: string;
}

export interface SnapshotPurgeResult {
  ok: boolean;
  id: string;
  snapshot_name: string;
  freed_bytes: number;
}

export interface ActivityLogEntry {
  id: number;
  source: string;
  action: string;
  profile_id: string | null;
  profile_name: string | null;
  success: boolean;
  detail: string;
  created_at: string;
}

export interface CliPathStatus {
  exe_dir: string;
  cli_exists: boolean;
  in_user_path: boolean;
}

export interface BraveInstallation {
  found: boolean;
  path: string | null;
  version: string | null;
  source: string;
  is_standard_path: boolean;
}

export interface StorageInfo {
  configured: boolean;
  storage_online?: boolean;
  app_data_dir: string;
  data_root: string | null;
  trash_dir: string | null;
  backups_dir: string | null;
  free_bytes: number | null;
  installation_id: string | null;
  cdp_port: number;
  minimize_to_tray: boolean;
  auto_start: boolean;
}

export interface EligibleVolume {
  drive_root: string;
  volume_guid: string;
  free_bytes: number;
  suggested_path: string;
}

export interface ErrorPayload {
  ok: boolean;
  code: string;
  message: string;
  id?: string;
  details?: Record<string, unknown>;
}

/** 统一解析 Tauri 命令返回的错误结构 */
export function parseError(err: unknown): ErrorPayload {
  if (typeof err === "object" && err !== null && "code" in err && "message" in err) {
    return err as ErrorPayload;
  }
  return {
    ok: false,
    code: "INTERNAL_ERROR",
    message: typeof err === "string" ? err : "发生未知错误",
  };
}

/** 格式化字节数为人类可读体积 */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined) return "未知";
  const gb = bytes / (1024 * 1024 * 1024);
  if (gb >= 1) return `${gb.toFixed(2)} GB`;
  const mb = bytes / (1024 * 1024);
  if (mb >= 1) return `${mb.toFixed(1)} MB`;
  return `${Math.max(1, Math.round(bytes / 1024))} KB`;
}

/** 根据磁盘体积扫描状态格式化展示文案（首次未统计完显示“待统计”，绝不误报为 0 B） */
export function formatProfileSize(p: Pick<ProfileDetail, "size_bytes" | "size_status" | "size_calculated_at">): string {
  const st = p.size_status;
  if (st === "pending" && !p.size_calculated_at) return "待统计";
  if (st === "scanning" && !p.size_calculated_at) return "统计中...";
  if (st === "error" && !p.size_calculated_at) return "统计异常";
  if (st === "scanning") return `${formatBytes(p.size_bytes)} · 更新中`;
  return formatBytes(p.size_bytes);
}

export const api = {
  listProfiles: (refreshSizes = false, forceRuntimeRefresh = false) =>
    invoke<ProfileDetail[]>("list_profiles", { refreshSizes, forceRuntimeRefresh }),
  listProfilesPage: (params: {
    page?: number;
    pageSize?: number;
    search?: string | null;
    filter?: "all" | "running" | "error" | "locked";
    platform?: AccountPlatform | null;
    refreshSizes?: boolean;
    forceRuntimeRefresh?: boolean;
  }) =>
    invoke<ProfileDetailPage>("list_profiles_page", {
      page: params.page ?? 1,
      pageSize: params.pageSize ?? 24,
      search: params.search?.trim() ? params.search.trim() : null,
      filter: params.filter ?? "all",
      platform: params.platform ?? null,
      refreshSizes: params.refreshSizes ?? false,
      forceRuntimeRefresh: params.forceRuntimeRefresh ?? false,
    }),
  rescanProfileSizes: (ids?: string[]) =>
    invoke<number>("rescan_profile_sizes", { ids: ids && ids.length > 0 ? ids : null }),
  createProfile: (payload: {
    name: string;
    accounts: string[];
    notes?: string | null;
    themeColor?: string | null;
    locked: boolean;
  }) =>
    invoke<ProfileDetail>("create_profile", {
      name: payload.name,
      accounts: payload.accounts,
      notes: payload.notes || null,
      themeColor: payload.themeColor || null,
      locked: payload.locked,
    }),
  updateProfile: (payload: {
    id: string;
    name: string;
    accounts: string[];
    notes?: string | null;
    themeColor?: string | null;
    locked: boolean;
  }) =>
    invoke<ProfileDetail>("update_profile", {
      id: payload.id,
      name: payload.name,
      accounts: payload.accounts,
      notes: payload.notes || null,
      themeColor: payload.themeColor || null,
      locked: payload.locked,
    }),
  openProfile: (
    id: string,
    switchIfBusy = false,
    expectedRunningId?: string | null,
    expectedRunningGenerationId?: string | null
  ) =>
    invoke<OpenResult>("open_profile", {
      id,
      switchIfBusy,
      expectedRunningId: expectedRunningId || null,
      expectedRunningGenerationId: expectedRunningGenerationId || null,
    }),
  closeProfile: (id: string) => invoke<CloseResult>("close_profile", { id }),
  deleteProfile: (id: string, confirmed: boolean) =>
    invoke<DeleteResult>("delete_profile", { id, confirmed }),
  resolveErrorProfile: (id: string, action: "retry" | "remove", confirmed: boolean) =>
    invoke("resolve_error_profile", { id, action, confirmed }),
  setProfilePinned: (id: string, pinned: boolean) =>
    invoke<boolean>("set_profile_pinned", { id, pinned }),
  setProfileLocked: (id: string, locked: boolean) =>
    invoke<boolean>("set_profile_locked", { id, locked }),
  clearProfileCache: (id: string) => invoke<CacheCleanResult>("clear_profile_cache", { id }),
  backupProfile: (id: string) => invoke<BackupResult>("backup_profile", { id }),
  pickAndRestoreBackup: (id: string, allowLegacyWithoutManifest = false) =>
    invoke<BackupRestoreResult | null>("pick_and_restore_backup", {
      id,
      allowLegacyWithoutManifest,
    }),
  listRollbackSnapshots: (id: string) =>
    invoke<RollbackSnapshot[]>("list_rollback_snapshots", { id }),
  restoreRollbackSnapshot: (id: string, snapshotName: string) =>
    invoke("restore_rollback_snapshot", { id, snapshotName }),
  purgeRollbackSnapshot: (id: string, snapshotName: string, confirmed: boolean) =>
    invoke<SnapshotPurgeResult>("purge_rollback_snapshot", {
      id,
      snapshotName,
      confirmed,
    }),
  listActivityLogs: (limit = 100) => invoke<ActivityLogEntry[]>("list_activity_logs", { limit }),
  clearActivityLogs: () => invoke<void>("clear_activity_logs"),
  listTrashProfiles: () => invoke<TrashedProfile[]>("list_trash_profiles"),
  restoreTrashedProfile: (id: string) =>
    invoke<RestoreResult>("restore_trashed_profile", { id }),
  purgeTrashedProfile: (id: string, confirmed: boolean) =>
    invoke<PurgeResult>("purge_trashed_profile", { id, confirmed }),
  createDesktopShortcut: (id: string, withCdp: boolean) =>
    invoke<string>("create_desktop_shortcut", { id, withCdp }),
  getBraveInstallation: () => invoke<BraveInstallation>("get_brave_installation"),
  setBraveInstallation: (path: string) =>
    invoke<BraveInstallation>("set_brave_installation", { path }),
  pickBraveExecutable: () => invoke<BraveInstallation | null>("pick_brave_executable"),
  getStorageInfo: () => invoke<StorageInfo>("get_storage_info"),
  getEligibleVolumes: () => invoke<EligibleVolume[]>("get_eligible_volumes"),
  getInitError: () => invoke<string | null>("get_init_error"),
  backupMetadataDatabase: () => invoke<string>("backup_metadata_database"),
  restoreMissingMetadataDatabase: () =>
    invoke<StorageInfo | null>("restore_missing_metadata_database"),
  configureDataRoot: (path?: string | null) =>
    invoke<StorageInfo | null>("configure_data_root", { path: path || null }),
  setCdpPort: (port: number) => invoke<number>("set_cdp_port", { port }),
  setMinimizeToTray: (enabled: boolean) =>
    invoke<boolean>("set_minimize_to_tray", { enabled }),
  setAutoStart: (enabled: boolean) => invoke<boolean>("set_auto_start", { enabled }),
  queryCliPathStatus: () => invoke<CliPathStatus>("query_cli_path_status"),
  toggleCliUserPath: (enable: boolean) =>
    invoke<CliPathStatus>("toggle_cli_user_path", { enable }),
  openAllowedFolder: (target: string) => invoke<void>("open_allowed_folder", { target }),
};
