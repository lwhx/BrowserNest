<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { NButton, NCard, NEmpty, NSpace, NTag, useMessage } from "naive-ui";
import { api, parseError, type ActivityLogEntry } from "../api/client";

const message = useMessage();

const loading = ref(false);
const logs = ref<ActivityLogEntry[]>([]);
const filterMode = ref<"all" | "cli" | "error">("all");

const filteredLogs = computed(() => {
  if (filterMode.value === "cli") {
    return logs.value.filter((l) => l.source === "cli");
  }
  if (filterMode.value === "error") {
    return logs.value.filter((l) => !l.success);
  }
  return logs.value;
});

function actionLabel(action: string): string {
  switch (action) {
    case "open":
      return "打开环境";
    case "close":
      return "优雅关闭";
    case "create":
      return "新建环境";
    case "delete":
      return "移入回收站";
    case "clear_cache":
      return "清理缓存";
    case "backup":
      return "冷备份";
    case "restore_backup":
      return "恢复备份";
    default:
      return action;
  }
}

function formatTime(iso: string): string {
  try {
    return new Date(iso).toLocaleString("zh-CN", { hour12: false });
  } catch {
    return iso.slice(0, 19).replace("T", " ");
  }
}

async function fetchLogs() {
  loading.value = true;
  try {
    logs.value = await api.listActivityLogs(120);
  } catch (err) {
    message.error(parseError(err).message);
  } finally {
    loading.value = false;
  }
}

async function handleClear() {
  try {
    await api.clearActivityLogs();
    logs.value = [];
    message.success("已清空活动记录");
  } catch (err) {
    message.error(parseError(err).message);
  }
}

onMounted(fetchLogs);
</script>

<template>
  <div class="activity-page">
    <n-card title="GUI / CLI 活动调用记录（最近 120 条）" size="small">
      <template #header-extra>
        <n-space size="small">
          <n-button
            size="small"
            :type="filterMode === 'all' ? 'primary' : 'default'"
            :secondary="filterMode !== 'all'"
            @click="filterMode = 'all'"
          >
            全部
          </n-button>
          <n-button
            size="small"
            :type="filterMode === 'cli' ? 'primary' : 'default'"
            :secondary="filterMode !== 'cli'"
            @click="filterMode = 'cli'"
          >
            仅 AI / CLI
          </n-button>
          <n-button
            size="small"
            :type="filterMode === 'error' ? 'error' : 'default'"
            :secondary="filterMode !== 'error'"
            @click="filterMode = 'error'"
          >
            仅失败
          </n-button>
          <n-button size="small" secondary :loading="loading" @click="fetchLogs">
            刷新
          </n-button>
          <n-button size="small" quaternary type="error" @click="handleClear">
            清空
          </n-button>
        </n-space>
      </template>

      <n-empty
        v-if="filteredLogs.length === 0"
        description="暂无符合条件的活动记录"
        style="padding: 36px 0"
      />

      <div v-else class="log-list">
        <div v-for="item in filteredLogs" :key="item.id" class="log-row">
          <div class="log-left">
            <n-tag
              size="small"
              :type="item.source === 'cli' ? 'info' : 'default'"
              :bordered="false"
            >
              {{ item.source === "cli" ? "AI / CLI" : "桌面端" }}
            </n-tag>
            <n-tag
              size="small"
              :type="item.success ? 'success' : 'error'"
              :bordered="false"
            >
              {{ item.success ? "成功" : "失败" }}
            </n-tag>
            <span class="log-action">{{ actionLabel(item.action) }}</span>
            <strong v-if="item.profile_name" class="log-target">
              {{ item.profile_name }}
            </strong>
            <span class="log-detail">{{ item.detail }}</span>
          </div>
          <span class="log-time">{{ formatTime(item.created_at) }}</span>
        </div>
      </div>
    </n-card>
  </div>
</template>

<style scoped>
.activity-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.log-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.log-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 12px;
  border-radius: 8px;
  background: #f8fafc;
  border: 1px solid #e2e8f0;
  font-size: 13px;
}

.log-left {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  min-width: 0;
}

.log-action {
  font-weight: 600;
  color: #334155;
}

.log-target {
  color: #0f172a;
}

.log-detail {
  color: #475569;
  word-break: break-word;
}

.log-time {
  font-size: 12px;
  color: #64748b;
  flex-shrink: 0;
}
</style>
