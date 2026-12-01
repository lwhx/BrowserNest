<script setup lang="ts">
import { defineAsyncComponent, onMounted, onUnmounted, ref } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  createDiscreteApi,
  NAlert,
  NButton,
  NConfigProvider,
  NLayout,
  NLayoutContent,
  NLayoutHeader,
  NMessageProvider,
  zhCN,
  dateZhCN,
} from "naive-ui";
import Profiles from "./views/Profiles.vue";
import { api } from "./api/client";

// 非首屏标签页按需异步加载，缩小首屏渲染包体积
const Activity = defineAsyncComponent(() => import("./views/Activity.vue"));
const Settings = defineAsyncComponent(() => import("./views/Settings.vue"));
const { message: discreteMessage } = createDiscreteApi(["message"]);

const activeTab = ref<"profiles" | "activity" | "settings">("profiles");
const storageConfigured = ref(true);
const hasOfflineProfiles = ref(false);
let unlistenCloseBlocked: UnlistenFn | null = null;

async function refreshStorageFlag() {
  try {
    const info = await api.getStorageInfo();
    storageConfigured.value = info.configured;
    if (!info.configured) {
      // 若本地 data 目录已存在历史账号，默认留在账号页展示已读取数据，仅顶部提示关联 Brave 目录
      try {
        const list = await api.listProfiles(false);
        hasOfflineProfiles.value = list.length > 0;
      } catch {
        hasOfflineProfiles.value = false;
      }
      if (!hasOfflineProfiles.value) {
        activeTab.value = "settings";
      }
    } else {
      hasOfflineProfiles.value = false;
    }
  } catch {
    storageConfigured.value = false;
    activeTab.value = "settings";
  }
}

function handleConfigured() {
  storageConfigured.value = true;
  hasOfflineProfiles.value = false;
  activeTab.value = "profiles";
}

onMounted(async () => {
  await refreshStorageFlag();
  unlistenCloseBlocked = await listen("close-blocked-busy", () => {
    discreteMessage.warning("正在执行备份、恢复或删除等关键磁盘任务，请等待完成后再关闭窗口。");
  });
});

onUnmounted(() => {
  if (unlistenCloseBlocked) {
    unlistenCloseBlocked();
    unlistenCloseBlocked = null;
  }
});
</script>

<template>
  <n-config-provider :locale="zhCN" :date-locale="dateZhCN">
    <n-message-provider>
      <n-layout class="app-shell">
        <n-layout-header bordered class="app-header">
          <div class="brand">
            <span class="brand-badge">BN</span>
            <div>
              <div class="brand-title">BrowserNest</div>
              <div class="brand-sub">非 C 盘独立 Brave 账号 · 多环境受控 AI 协作</div>
            </div>
          </div>

          <nav class="nav-switch" role="tablist" aria-label="主导航切换">
            <button
              type="button"
              role="tab"
              class="nav-btn"
              :class="{ active: activeTab === 'profiles' }"
              :aria-selected="activeTab === 'profiles'"
              @click="activeTab = 'profiles'"
            >
              账号环境
            </button>
            <button
              type="button"
              role="tab"
              class="nav-btn"
              :class="{ active: activeTab === 'activity' }"
              :aria-selected="activeTab === 'activity'"
              @click="activeTab = 'activity'"
            >
              活动记录
            </button>
            <button
              type="button"
              role="tab"
              class="nav-btn"
              :class="{ active: activeTab === 'settings' }"
              :aria-selected="activeTab === 'settings'"
              @click="activeTab = 'settings'"
            >
              设置与 AI 接入
              <span v-if="!storageConfigured" class="nav-dot" />
            </button>
          </nav>
        </n-layout-header>

        <n-layout-content class="app-content">
          <n-alert
            v-if="!storageConfigured && activeTab !== 'settings'"
            type="warning"
            :bordered="false"
            style="margin-bottom: 16px"
          >
            <div style="display: flex; align-items: center; justify-content: space-between; gap: 12px">
              <span v-if="hasOfflineProfiles">
                已自动读取本地 data 目录中的账号数据；当前尚未关联有效的非 C 盘 Brave 用户数据目录，请前往「设置与 AI 接入」指定目录（不会覆盖现有账号数据）。
              </span>
              <span v-else>
                尚未选择非 C 盘 Brave 用户数据目录，请先在「设置与 AI 接入」中指定后再新建账号环境。
              </span>
              <n-button size="small" type="primary" @click="activeTab = 'settings'">
                前往设置
              </n-button>
            </div>
          </n-alert>

          <Profiles v-if="activeTab === 'profiles'" />
          <Activity v-else-if="activeTab === 'activity'" />
          <Settings v-else @configured="handleConfigured" />
        </n-layout-content>
      </n-layout>
    </n-message-provider>
  </n-config-provider>
</template>

<style>
html,
body,
#app {
  margin: 0;
  padding: 0;
  height: 100%;
  background: #f8fafc;
  font-family: "Microsoft YaHei UI", "Segoe UI", system-ui, sans-serif;
}

.app-shell {
  min-height: 100vh;
  background: #f8fafc;
}

.app-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 14px 24px;
  background: #ffffff;
}

.brand {
  display: flex;
  align-items: center;
  gap: 12px;
}

.brand-badge {
  width: 36px;
  height: 36px;
  border-radius: 9px;
  background: linear-gradient(135deg, #fb7185, #e11d48);
  color: #ffffff;
  font-weight: 700;
  font-size: 14px;
  display: flex;
  align-items: center;
  justify-content: center;
}

.brand-title {
  font-size: 16px;
  font-weight: 700;
  color: #0f172a;
  line-height: 1.2;
}

.brand-sub {
  font-size: 12px;
  color: #64748b;
}

.nav-switch {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 4px;
  border-radius: 10px;
  background: #f1f5f9;
  border: 1px solid #cbd5e1;
}

.nav-btn {
  position: relative;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  min-width: 108px;
  height: 36px;
  padding: 0 16px;
  border: none;
  border-radius: 7px;
  background: transparent;
  color: #334155;
  font-size: 14px;
  font-weight: 600;
  font-family: inherit;
  cursor: pointer;
  transition: background-color 0.18s ease, color 0.18s ease, box-shadow 0.18s ease;
}

.nav-btn:hover:not(.active) {
  background: #e2e8f0;
  color: #0f172a;
}

.nav-btn.active {
  background: #0f172a;
  color: #ffffff;
  box-shadow: 0 2px 6px rgba(15, 23, 42, 0.22);
}

.nav-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: #ef4444;
}

.app-content {
  padding: 20px 24px;
  max-width: 1200px;
  margin: 0 auto;
  background: transparent;
}
</style>
