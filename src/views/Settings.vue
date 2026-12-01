<script setup lang="ts">
import { onMounted, ref } from "vue";
import {
  NAlert,
  NButton,
  NCard,
  NDescriptions,
  NDescriptionsItem,
  NEmpty,
  NInputNumber,
  NModal,
  NSpace,
  NSwitch,
  NTag,
  useMessage,
} from "naive-ui";
import {
  api,
  formatBytes,
  parseError,
  type BraveInstallation,
  type CliPathStatus,
  type EligibleVolume,
  type StorageInfo,
  type TrashedProfile,
} from "../api/client";

const emit = defineEmits<{
  (e: "configured"): void;
}>();

const message = useMessage();

const brave = ref<BraveInstallation | null>(null);
const storage = ref<StorageInfo | null>(null);
const volumes = ref<EligibleVolume[]>([]);
const initError = ref<string | null>(null);
const cliPathStatus = ref<CliPathStatus | null>(null);
const trashItems = ref<TrashedProfile[]>([]);

const cdpPort = ref<number>(19222);
const minimizeToTray = ref<boolean>(true);
const autoStart = ref<boolean>(false);
const savingPort = ref(false);
const configuringRoot = ref(false);
const managingMetadataBackup = ref(false);
const togglingPath = ref(false);
const busyTrashId = ref<string | null>(null);

// 彻底清理二次确认弹窗
const showPurgeModal = ref(false);
const purgeTarget = ref<TrashedProfile | null>(null);

async function loadAll() {
  // Bug 17：采用 Promise.allSettled 局部容错加载，单个子模块异常（如回收站多副本冲突）不再拖垮整个设置页
  const results = await Promise.allSettled([
    api.getBraveInstallation(),
    api.getStorageInfo(),
    api.getEligibleVolumes(),
    api.getInitError(),
    api.queryCliPathStatus(),
    api.listTrashProfiles(),
  ]);

  const errors: string[] = [];
  if (results[0].status === "fulfilled") {
    brave.value = results[0].value;
  } else {
    errors.push(`Brave 检测失败：${parseError(results[0].reason).message}`);
  }
  if (results[1].status === "fulfilled") {
    const s = results[1].value;
    storage.value = s;
    cdpPort.value = s.cdp_port;
    minimizeToTray.value = s.minimize_to_tray;
    autoStart.value = s.auto_start;
    if (s.configured && s.storage_online === false) {
      errors.push("Brave 用户数据磁盘当前已离线或卷身份发生变化，写操作已锁定保护。");
    }
  } else {
    errors.push(`存储信息读取失败：${parseError(results[1].reason).message}`);
  }
  if (results[2].status === "fulfilled") {
    volumes.value = results[2].value;
  }
  if (results[3].status === "fulfilled") {
    initError.value = results[3].value;
  }
  if (results[4].status === "fulfilled") {
    cliPathStatus.value = results[4].value;
  }
  if (results[5].status === "fulfilled") {
    trashItems.value = results[5].value;
  } else {
    trashItems.value = [];
    errors.push(`回收站检查异常：${parseError(results[5].reason).message}`);
  }

  for (const msg of errors) {
    message.warning(msg);
  }
}

async function handleConfigureRoot(suggestedPath?: string) {
  configuringRoot.value = true;
  try {
    const res = await api.configureDataRoot(suggestedPath || null);
    if (res) {
      storage.value = res;
      initError.value = null;
      message.success(`数据根目录已生效：${res.data_root}`);
      emit("configured");
      await loadAll();
    }
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    configuringRoot.value = false;
  }
}

async function handleBackupMetadata() {
  managingMetadataBackup.value = true;
  try {
    const path = await api.backupMetadataDatabase();
    message.success(`元数据库备份已保存：${path}`);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    managingMetadataBackup.value = false;
  }
}

async function handleRestoreMetadata() {
  managingMetadataBackup.value = true;
  try {
    const result = await api.restoreMissingMetadataDatabase();
    if (result) {
      storage.value = result;
      initError.value = null;
      message.success("元数据库已恢复");
      emit("configured");
      await loadAll();
    }
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    managingMetadataBackup.value = false;
  }
}

async function handlePickBrave() {
  try {
    const res = await api.pickBraveExecutable();
    if (res) {
      brave.value = res;
      message.success("已更新 Brave 可执行文件路径");
    }
  } catch (err) {
    message.error(parseError(err).message);
  }
}

async function handleSavePort() {
  savingPort.value = true;
  try {
    const saved = await api.setCdpPort(cdpPort.value);
    cdpPort.value = saved;
    if (storage.value) storage.value.cdp_port = saved;
    message.success(`已保存首选 CDP 端口 ${saved}`);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    savingPort.value = false;
  }
}

async function handleToggleMinimizeToTray(val: boolean) {
  try {
    const saved = await api.setMinimizeToTray(val);
    minimizeToTray.value = saved;
    message.success(
      saved ? "已开启：关闭主窗口时最小化到托盘常驻" : "已关闭：关闭主窗口时直接退出管理器"
    );
  } catch (err) {
    minimizeToTray.value = !val;
    message.error(parseError(err).message);
  }
}

async function handleToggleAutoStart(val: boolean) {
  try {
    const saved = await api.setAutoStart(val);
    autoStart.value = saved;
    message.success(
      saved ? "已开启：开机自动静默驻留托盘（不弹窗）" : "已关闭开机自启动"
    );
  } catch (err) {
    autoStart.value = !val;
    message.error(parseError(err).message);
  }
}

async function handleToggleUserPath(enable: boolean) {
  togglingPath.value = true;
  try {
    const st = await api.toggleCliUserPath(enable);
    cliPathStatus.value = st;
    message.success(
      st.in_user_path
        ? "已将 browsernest-cli 所在目录加入用户 PATH（新打开的终端/AI 立即生效）"
        : "已从用户 PATH 中移除"
    );
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    togglingPath.value = false;
  }
}

async function handleRestoreTrash(item: TrashedProfile) {
  busyTrashId.value = item.id;
  try {
    const res = await api.restoreTrashedProfile(item.id);
    message.success(
      res.renamed
        ? `原名已被占用，已恢复为「${res.name}」`
        : `已无损恢复账号环境「${res.name}」`
    );
    await loadAll();
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyTrashId.value = null;
  }
}

function askPurge(item: TrashedProfile) {
  purgeTarget.value = item;
  showPurgeModal.value = true;
}

async function handleConfirmPurge() {
  if (!purgeTarget.value) return;
  busyTrashId.value = purgeTarget.value.id;
  try {
    const res = await api.purgeTrashedProfile(purgeTarget.value.id, true);
    message.success(`已彻底清理，释放磁盘空间 ${formatBytes(res.freed_bytes)}`);
    showPurgeModal.value = false;
    await loadAll();
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    busyTrashId.value = null;
  }
}

async function handleOpenFolder(path: string | null | undefined) {
  if (!path) return;
  try {
    await api.openAllowedFolder(path);
  } catch (err) {
    message.error(parseError(err).message);
  }
}

onMounted(loadAll);
</script>

<template>
  <div class="settings-page">
    <!-- 1. 存储位置：BrowserNest 本体 data 目录 + 非 C 盘 Brave 用户数据目录 -->
    <n-card title="数据存储位置（BrowserNest 本体数据随程序，Brave 用户数据非 C 盘隔离）" size="small">
      <template #header-extra>
        <n-space size="small">
          <n-button
            v-if="storage?.app_data_dir"
            size="small"
            secondary
            @click="handleOpenFolder(storage?.app_data_dir)"
          >
            打开本体 data 目录
          </n-button>
          <n-button
            v-if="storage?.configured"
            size="small"
            secondary
            :disabled="storage?.storage_online === false"
            @click="handleOpenFolder(storage?.data_root)"
          >
            打开 Brave 数据目录
          </n-button>
          <n-button
            v-if="storage?.configured && storage?.backups_dir"
            size="small"
            secondary
            :disabled="storage?.storage_online === false"
            @click="handleOpenFolder(storage?.backups_dir)"
          >
            打开备份目录
          </n-button>
          <n-button
            size="small"
            type="primary"
            :secondary="Boolean(storage?.configured)"
            :loading="configuringRoot"
            @click="handleConfigureRoot()"
          >
            {{ storage?.configured ? "更换 Brave 数据目录" : "选择非 C 盘 Brave 目录" }}
          </n-button>
        </n-space>
      </template>

      <n-alert v-if="initError" type="error" :bordered="false" style="margin-bottom: 12px">
        上次配置的 Brave 用户数据目录不可用：{{ initError }}
      </n-alert>

      <n-space v-if="storage?.configured || initError" style="margin-bottom: 12px">
        <n-button
          v-if="storage?.configured"
          size="small"
          :loading="managingMetadataBackup"
          @click="handleBackupMetadata"
        >
          备份元数据库
        </n-button>
        <n-button
          v-else
          size="small"
          :loading="managingMetadataBackup"
          :disabled="configuringRoot"
          @click="handleRestoreMetadata"
        >
          从备份恢复缺失的元数据库
        </n-button>
      </n-space>

      <template v-if="!storage?.configured">
        <n-alert type="warning" :bordered="false" style="margin-bottom: 12px">
          BrowserNest 本体数据已保存在 <code>{{ storage?.app_data_dir }}</code>；请为 Brave 用户数据指定一个独立的非 C 盘本地 NTFS 目录：
        </n-alert>

        <div v-if="volumes.length > 0" class="volume-list">
          <div v-for="v in volumes" :key="v.drive_root" class="volume-item">
            <div>
              <strong>{{ v.suggested_path }}</strong>
              <span class="vol-free">可用空间：{{ formatBytes(v.free_bytes) }}</span>
            </div>
            <n-button
              size="small"
              type="primary"
              :loading="configuringRoot"
              @click="handleConfigureRoot(v.suggested_path)"
            >
              一键使用此目录
            </n-button>
          </div>
        </div>
        <n-alert v-else type="error" :bordered="false">
          当前未检测到除 C 盘外的本地固定 NTFS 分区，请先准备非 C 盘 NTFS 分区。
        </n-alert>
      </template>

      <n-descriptions v-else :column="1" label-placement="left" bordered size="small">
        <n-descriptions-item label="当前状态">
          <n-tag v-if="storage.storage_online !== false" type="success" size="small">
            已就绪（便携模式 + 非 C 盘隔离生效）
          </n-tag>
          <n-tag v-else type="error" size="small">
            数据盘离线或卷身份不匹配（写操作已自动锁定，请检查磁盘连接）
          </n-tag>
        </n-descriptions-item>
        <n-descriptions-item label="BrowserNest 本体数据">
          <code>{{ storage.app_data_dir }}</code>（数据库、日志、界面缓存，固定随程序）
        </n-descriptions-item>
        <n-descriptions-item label="Brave 用户数据根">
          <code>{{ storage.data_root }}</code>（profiles / downloads / trash / backups）
        </n-descriptions-item>
        <n-descriptions-item label="冷备份目录">
          <code>{{ storage.backups_dir }}</code>
        </n-descriptions-item>
        <n-descriptions-item label="磁盘剩余空间">
          {{ formatBytes(storage.free_bytes) }}
        </n-descriptions-item>
      </n-descriptions>
    </n-card>

    <!-- 2. 窗口常驻、开机自启与 CLI 全局 PATH 注册 -->
    <n-card title="运行偏好与 CLI 全局 PATH" size="small">
      <div class="pref-row">
        <div>
          <div class="pref-title">关闭主窗口时最小化到系统托盘</div>
          <div class="pref-desc">开启后点右上角 × 仅隐藏至右下角托盘常驻，AI 调用 CLI 零延迟响应；右键托盘可随时退出。</div>
        </div>
        <n-switch
          :value="minimizeToTray"
          :disabled="!storage?.configured"
          @update:value="handleToggleMinimizeToTray"
        />
      </div>

      <div class="pref-divider" />

      <div class="pref-row">
        <div>
          <div class="pref-title">开机静默自启动（仅驻留系统托盘）</div>
          <div class="pref-desc">登录 Windows 后自动以 <code>--background</code> 启动核心驻留托盘，不弹主窗口、不占内存。</div>
        </div>
        <n-switch
          :value="autoStart"
          :disabled="!storage?.configured"
          @update:value="handleToggleAutoStart"
        />
      </div>

      <div class="pref-divider" />

      <div v-if="cliPathStatus" class="pref-row">
        <div>
          <div class="pref-title">
            注册 <code>browsernest-cli.exe</code> 到当前用户 PATH
            <n-tag
              :type="cliPathStatus.in_user_path ? 'success' : 'default'"
              size="tiny"
              style="margin-left: 8px"
            >
              {{ cliPathStatus.in_user_path ? "已注册" : "未注册" }}
            </n-tag>
          </div>
          <div class="pref-desc">
            程序目录：<code>{{ cliPathStatus.exe_dir }}</code>
          </div>
        </div>
        <n-button
          size="small"
          :type="cliPathStatus.in_user_path ? 'default' : 'primary'"
          :secondary="cliPathStatus.in_user_path"
          :loading="togglingPath"
          @click="handleToggleUserPath(!cliPathStatus.in_user_path)"
        >
          {{ cliPathStatus.in_user_path ? "从 PATH 移除" : "一键加入 PATH" }}
        </n-button>
      </div>
    </n-card>

    <!-- 3. Brave 浏览器检测 -->
    <n-card title="本机官方 Brave 稳定版" size="small">
      <template #header-extra>
        <n-space size="small">
          <n-button size="small" secondary @click="loadAll">重新检测</n-button>
          <n-button
            size="small"
            type="primary"
            secondary
            :disabled="!storage?.configured"
            @click="handlePickBrave"
          >
            手动选择 brave.exe
          </n-button>
        </n-space>
      </template>

      <n-descriptions v-if="brave" :column="1" label-placement="left" bordered size="small">
        <n-descriptions-item label="检测状态">
          <n-tag :type="brave.found ? 'success' : 'error'" size="small">
            {{ brave.found ? "已就绪" : "未找到 Brave" }}
          </n-tag>
          <n-tag
            v-if="brave.found && !brave.is_standard_path"
            type="warning"
            size="small"
            style="margin-left: 8px"
          >
            非标准安装路径，请确认来源可信
          </n-tag>
        </n-descriptions-item>
        <n-descriptions-item label="可执行路径">
          <code>{{ brave.path || "未配置" }}</code>
        </n-descriptions-item>
        <n-descriptions-item label="版本号">
          {{ brave.version || "未知" }}
        </n-descriptions-item>
      </n-descriptions>
    </n-card>

    <!-- 4. 受控本地 CDP 与 CLI 命令参考 -->
    <n-card title="本地 AI 受控 CDP 接入（仅限 127.0.0.1 回环）" size="small">
      <div class="cdp-row">
        <span>首选调试端口（1024–65535）</span>
        <n-input-number v-model:value="cdpPort" :min="1024" :max="65535" style="width: 140px" />
        <n-button
          type="primary"
          size="small"
          :disabled="!storage?.configured"
          :loading="savingPort"
          @click="handleSavePort"
        >
          保存首选端口
        </n-button>
      </div>

      <n-alert type="info" :bordered="false" style="margin-top: 12px">
        <div>各环境独立分配回环端口。新启动时从首选端口起查找可用端口，最多再查找后续 20 个端口。实际连接地址见运行概览或 CLI 返回值。</div>
        <pre class="cli-example"># 按绑定账号打开指定环境，输出实际 CDP 地址
browsernest-cli open --name "抖音-01" --json

# 查看所有活动环境
browsernest-cli active --all --json

# 仅关闭指定环境，也可用 --id 指定 UUID
browsernest-cli close --name "抖音-01" --json</pre>
      </n-alert>
    </n-card>

    <!-- 5. 本地回收站管理 -->
    <n-card v-if="storage?.configured" title="本地回收站管理（已删除账号可恢复或彻底释放空间）" size="small">
      <template #header-extra>
        <n-button size="small" secondary @click="loadAll">刷新列表</n-button>
      </template>

      <n-empty
        v-if="trashItems.length === 0"
        description="回收站当前为空"
        size="small"
        style="padding: 16px 0"
      />

      <div v-else class="trash-list">
        <div v-for="item in trashItems" :key="item.id" class="trash-item">
          <div class="trash-info">
            <div class="trash-title">
              <strong>{{ item.name }}</strong>
              <n-tag
                v-if="item.healthy !== false"
                size="tiny"
                :bordered="false"
                style="margin-left: 8px"
              >
                {{ formatBytes(item.size_bytes) }}
              </n-tag>
              <n-tag
                v-else
                size="tiny"
                type="error"
                :bordered="false"
                style="margin-left: 8px"
              >
                目录冲突/异常
              </n-tag>
            </div>
            <div class="trash-meta">
              UUID: <code>{{ item.id }}</code>
              <span v-if="item.deleted_at" style="margin-left: 10px">
                删除时间：{{ item.deleted_at.slice(0, 19).replace("T", " ") }} UTC
              </span>
            </div>
            <div
              v-if="item.healthy === false && item.error_message"
              style="color: #dc2626; font-size: 12px; margin-top: 4px"
            >
              {{ item.error_message }}
            </div>
          </div>
          <n-space size="small">
            <n-button
              size="small"
              type="primary"
              secondary
              :disabled="item.healthy === false"
              :loading="busyTrashId === item.id"
              @click="handleRestoreTrash(item)"
            >
              一键恢复
            </n-button>
            <n-button
              size="small"
              type="error"
              quaternary
              :disabled="item.healthy === false"
              :loading="busyTrashId === item.id"
              @click="askPurge(item)"
            >
              彻底删除
            </n-button>
          </n-space>
        </div>
      </div>
    </n-card>

    <!-- 彻底清理二次确认弹窗 -->
    <n-modal
      v-model:show="showPurgeModal"
      preset="card"
      title="确认彻底删除回收站数据"
      style="width: 460px"
    >
      <p style="margin: 0 0 8px">
        即将永久删除回收站中的 <strong>{{ purgeTarget?.name }}</strong>（占用约
        {{ formatBytes(purgeTarget?.size_bytes) }}）。
      </p>
      <n-alert type="error" :bordered="false">
        此操作将永久移除该环境的磁盘目录与登录数据，无法撤销！
      </n-alert>
      <template #footer>
        <n-space justify="end">
          <n-button @click="showPurgeModal = false">取消</n-button>
          <n-button
            type="error"
            :loading="busyTrashId === purgeTarget?.id"
            @click="handleConfirmPurge"
          >
            确认永久删除
          </n-button>
        </n-space>
      </template>
    </n-modal>
  </div>
</template>

<style scoped>
.settings-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.volume-list,
.trash-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.volume-item,
.trash-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 14px;
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  background: #f8fafc;
}

.vol-free {
  margin-left: 12px;
  font-size: 12px;
  color: #64748b;
}

.pref-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
}

.pref-title {
  font-weight: 600;
  font-size: 14px;
  color: #0f172a;
}

.pref-desc {
  font-size: 12px;
  color: #64748b;
  margin-top: 2px;
}

.pref-divider {
  height: 1px;
  background: #f1f5f9;
  margin: 12px 0;
}

.cdp-row {
  display: flex;
  align-items: center;
  gap: 12px;
}

.cli-example {
  margin: 8px 0 0;
  padding: 10px;
  background: #0f172a;
  color: #e2e8f0;
  border-radius: 6px;
  font-size: 12px;
  overflow-x: auto;
}

.trash-info {
  min-width: 0;
}

.trash-meta {
  font-size: 12px;
  color: #64748b;
  margin-top: 2px;
}
</style>
