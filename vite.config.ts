import { defineConfig } from "vite";
import vue from "@vitejs/plugin-vue";

// Vite 构建配置，适配 Tauri 2 本地前端打包与开发服务器
export default defineConfig({
  plugins: [vue()],
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    host: "127.0.0.1",
    watch: {
      ignored: ["**/target/**", "**/src-tauri/**", "**/crates/**"],
    },
  },
  build: {
    target: "es2021",
    minify: "esbuild",
    sourcemap: false,
    rollupOptions: {
      output: {
        manualChunks(id) {
          const norm = id.replace(/\\/g, "/");
          if (norm.includes("/node_modules/@tauri-apps/")) {
            return "tauri-api";
          }
          // 必须使用精确目录边界 `/vue/`，防止误匹配 `vueuc` 导致与 `naive-ui` 形成 ESM 循环分包触发 TDZ 白屏
          if (norm.includes("/node_modules/vue/") || norm.includes("/node_modules/@vue/")) {
            return "vue-vendor";
          }
          if (
            norm.includes("/node_modules/naive-ui/") ||
            norm.includes("/node_modules/vueuc/") ||
            norm.includes("/node_modules/vooks/") ||
            norm.includes("/node_modules/vdirs/") ||
            norm.includes("/node_modules/seemly/") ||
            norm.includes("/node_modules/evtd/") ||
            norm.includes("/node_modules/treemate/") ||
            norm.includes("/node_modules/css-render/") ||
            norm.includes("/node_modules/@css-render/")
          ) {
            return "naive-ui";
          }
        },
      },
    },
  },
});
