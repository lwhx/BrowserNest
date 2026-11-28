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
          if (id.includes("node_modules/naive-ui")) {
            return "naive-ui";
          }
          if (id.includes("node_modules/vue") || id.includes("node_modules/@vue")) {
            return "vue-vendor";
          }
          if (id.includes("node_modules/@tauri-apps")) {
            return "tauri-api";
          }
        },
      },
    },
  },
});
