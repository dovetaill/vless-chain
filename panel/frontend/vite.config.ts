import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';
import { fileURLToPath, URL } from 'node:url';

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: { alias: { '@': fileURLToPath(new URL('./src', import.meta.url)) } },
  server: { proxy: { '/api': 'http://127.0.0.1:8088' } },
  build: {
    sourcemap: false,
    rollupOptions: {
      input: { index: "index.html", portal: "src/portal.ts" },
      output: {
        entryFileNames: chunk => chunk.name === "portal" ? "assets/portal.js" : "assets/[name]-[hash].js",
        // QRCode and React both use Vite's CommonJS interop. Keep it available to the standalone portal.
        manualChunks: { ui: ["react-dom/client", "radix-ui"], qrcode: ["qrcode", "\0commonjsHelpers.js"] },
      },
    },
  },
});
