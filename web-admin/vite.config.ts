import path from 'node:path';
import { fileURLToPath } from 'node:url';
import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

export default defineConfig(({ command }) => ({
  // Use relative './' base in production so crates/api can inject `<base href="/{secure_path}/" />`
  // dynamically for any configured admin `secure_path` without rebuilding frontend assets.
  base: command === 'build' ? './' : '/',
  plugins: [react(), tailwindcss()],
  resolve: {
    dedupe: ['react', 'react-dom'],
    alias: {
      '@': path.resolve(__dirname, './src'),
    },
  },
  build: {
    rollupOptions: {
      output: {
        manualChunks(id) {

          if (id.includes('node_modules/@tanstack/')) {
            return 'tanstack';
          }
          if (
            id.includes('node_modules/react/') ||
            id.includes('node_modules/react-dom/') ||
            id.includes('node_modules/@radix-ui/') ||
            id.includes('node_modules/@dnd-kit/') ||
            id.includes('node_modules/react-hook-form') ||
            id.includes('node_modules/zod')
          ) {
            return 'vendor';
          }
          return undefined;
        },
      },
    },
  },
  server: {
    fs: { allow: [__dirname, path.resolve(__dirname, '../web-shared')] },
    port: 5174,
    proxy: {
      '/api': {
        target: process.env.VITE_API_PROXY_TARGET ?? 'http://127.0.0.1:7001',
        changeOrigin: true,
      },
    },
  },
}));
