import { defineConfig } from "vite";

export default defineConfig({
  clearScreen: false,
  build: { rollupOptions: { input: ["index.html", "screen.html", "chat.html"] } },
  server: { port: 1430, strictPort: true, watch: { ignored: ["**/src-tauri/**"] } },
});
