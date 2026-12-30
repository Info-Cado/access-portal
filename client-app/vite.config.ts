import { defineConfig } from "vite"

export default defineConfig({
  // Tauri expects a fixed port and reads its own output, so keep Vite quiet.
  clearScreen: false,
  server: { port: 1421, strictPort: true, watch: { ignored: ["**/src-tauri/**"] } },
  build: { target: "es2022", outDir: "dist", emptyOutDir: true },
})
