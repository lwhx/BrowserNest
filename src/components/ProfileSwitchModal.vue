<script setup lang="ts">
import { NButton, NModal, NSpace } from "naive-ui";
import type { ProfileDetail } from "../api/client";

defineProps<{
  show: boolean;
  switching: boolean;
  blockingProfile: { id: string; name: string; generationId: string | null } | null;
  switchTarget: ProfileDetail | null;
}>();

const emit = defineEmits<{
  (e: "update:show", val: boolean): void;
  (e: "confirm"): void;
}>();
</script>

<template>
  <n-modal
    :show="show"
    preset="card"
    title="单开模式切号确认"
    :mask-closable="!switching"
    :close-on-esc="!switching"
    :closable="!switching"
    style="width: 460px"
    @update:show="(v) => emit('update:show', v)"
  >
    <p style="margin: 0 0 10px">
      当前正在运行 <strong>{{ blockingProfile?.name }}</strong>。为防止串号与本地 CDP 端口冲突，同一时间只允许运行一个受管账号。
    </p>
    <p style="margin: 0; color: #475569; font-size: 13px">
      点击下方按钮将先向「{{ blockingProfile?.name }}」发送优雅关闭信号（WM_CLOSE），退出后自动打开「{{ switchTarget?.name }}」。
    </p>
    <template #footer>
      <n-space justify="end">
        <n-button :disabled="switching" @click="emit('update:show', false)">取消</n-button>
        <n-button type="primary" :loading="switching" @click="emit('confirm')">
          优雅关闭旧账号并切换
        </n-button>
      </n-space>
    </template>
  </n-modal>
</template>
