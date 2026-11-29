import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { defineConfig, type Plugin } from 'vitest/config';
import react from '@vitejs/plugin-react';

/**
 * Writes brotli and gzip copies of every compressible file the build emits. The service sends the copy the browser
 * accepts (crates/cli/src/assets.rs), so the dashboard downloads about a quarter of its bytes and the service never
 * compresses a file at request time.
 */
function precompress(): Plugin {
  let outDir = 'dist';
  return {
    name: 'runtrace-precompress',
    apply: 'build',
    configResolved(c) { outDir = path.resolve(c.root, c.build.outDir); },
    closeBundle() {
      const walk = (dir: string): string[] => fs.readdirSync(dir, { withFileTypes: true })
        .flatMap((e) => (e.isDirectory() ? walk(path.join(dir, e.name)) : [path.join(dir, e.name)]));
      for (const file of walk(outDir)) {
        if (!/\.(js|css|html|svg|json|txt)$/.test(file)) continue;
        const data = fs.readFileSync(file);
        if (data.length < 1024) continue;
        const br = zlib.brotliCompressSync(data, { params: { [zlib.constants.BROTLI_PARAM_QUALITY]: 11, [zlib.constants.BROTLI_PARAM_SIZE_HINT]: data.length } });
        const gz = zlib.gzipSync(data, { level: 9 });
        if (br.length < data.length) fs.writeFileSync(`${file}.br`, br);
        if (gz.length < data.length) fs.writeFileSync(`${file}.gz`, gz);
      }
    },
  };
}

/**
 * Preloads the Latin cuts of the two bundled fonts. They are otherwise found only once the stylesheet has been parsed,
 * and text drawn in the fallback first moves when they arrive.
 */
function preloadFonts(): Plugin {
  return {
    name: 'runtrace-preload-fonts',
    apply: 'build',
    transformIndexHtml: {
      order: 'post',
      handler(_html, ctx) {
        const files = Object.keys(ctx.bundle ?? {}).filter((f) => /\/geist(-mono)?-latin-wght-normal-[^/]+\.woff2$/.test(f));
        return files.map((f) => ({ tag: 'link', attrs: { rel: 'preload', href: `/${f}`, as: 'font', type: 'font/woff2', crossorigin: '' }, injectTo: 'head' as const }));
      },
    },
  };
}

export default defineConfig({
  plugins: [react(), precompress(), preloadFonts()],
  build: {
    chunkSizeWarningLimit: 700,
    rollupOptions: {
      output: {
        // React gets its own chunk. Left to itself it lands in the charts chunk, and then every page downloads the chart library.
        manualChunks: (id) => (/node_modules[\/](react|react-dom|scheduler)[\/]/.test(id) ? 'react' : /node_modules[\/](recharts|d3-|victory-vendor)/.test(id) ? 'charts' : undefined),
      },
    },
  },
  // Dev and preview proxy to a running service, so a built dashboard can be checked without replacing the deployed one.
  server: { proxy: { '/api': process.env.RUNTRACE_API ?? 'http://127.0.0.1:4310', '/health': process.env.RUNTRACE_API ?? 'http://127.0.0.1:4310' } },
  test: { environment: 'jsdom', setupFiles: ['./src/test-setup.ts'], include: ['src/**/*.test.{ts,tsx}'], restoreMocks: true },
});
