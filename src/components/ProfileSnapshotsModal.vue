<script setup lang="ts">
import { NAlert, NButton, NEmpty, NModal, NSpace } from "naive-ui";
import { formatBytes, type ProfileDetail, type RollbackSnapshot } from "../api/client";

defineProps<{
  show: boolean;
  target: ProfileDetail | null;
  snapshots: RollbackSnapshot[];
  loading: boolean;
  busySnapshotName: string | null;
}>();

const emit = defineEmits<{
  (e: "update:show", val: boolean): void;
  (e: "restore", snap: RollbackSnapshot): void;
  (e: "purge", snap: RollbackSnapshot): void;
}>();
</script>

<template>
  <n-modal
    :show="show"
    preset="card"
    :title="`恢复前保底快照管理 — ${target?.name || ''}`"
    :mask-closable="!busySnapshotName"
    :close-on-esc="!busySnapshotName"
    :closable="!busySnapshotName"
    style="width: 560px"
    @update:show="(v) => emit('update:show', v)"
  >
    <n-alert type="info" :bordered="false" style="margin-bottom: 12px">
      每次从 ZIP 恢复时，原有 <code>user-data</code> 会自动留存为保底快照。确认新数据正常后可在此清理释放磁盘空间，或一键回退至历史快照。
    </n-alert>
    <div v-if="loading" style="padding: 16px; text-align: center; color: #64748b">
      正在扫描历史快照...
    </div>
    <n-empty
      v-else-if="snapshots.length === 0"
      description="当前环境没有遗留的恢复前保底快照"
    />
    <div v-else style="display: flex; flex-direction: column; gap: 10px">
      <div
        v-for="snap in snapshots"
        :key="snap.snapshot_name"
        style="display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 10px 12px; border: 1px solid #e2e8f0; border-radius: 8px; background: #f8fafc"
      >
        <div style="min-width: 0">
          <div style="font-size: 12px; font-weight: 600; word-break: break-all">
            {{ snap.snapshot_name }}
          </div>
          <div style="font-size: 12px; color: #64748b; margin-top: 2px">
            体积：{{ formatBytes(snap.size_bytes) }} · 时间：{{ snap.created_at || "未知" }}
          </div>
        </div>
        <n-space size="small" style="flex-shrink: 0">
          <n-button
            size="tiny"
            type="warning"
            secondary
            :disabled="target?.status !== 'stopped' || target?.locked || Boolean(busySnapshotName)"
            :loading="busySnapshotName === snap.snapshot_name"
            @click="emit('restore', snap)"
          >
            回退
          </n-button>
          <n-button
            size="tiny"
            type="error"
            secondary
            :disabled="target?.status !== 'stopped' || target?.locked || Boolean(busySnapshotName)"
            :loading="busySnapshotName === snap.snapshot_name"
            @click="emit('purge', snap)"
          >
            彻底清理
          </n-button>
        </n-space>
      </div>
    </div>
    <template #footer>
      <n-space justify="end">
        <n-button :disabled="Boolean(busySnapshotName)" @click="emit('update:show', false)">
          关闭
        </n-button>
      </n-space>
    </template>
  </n-modal>
</template>
