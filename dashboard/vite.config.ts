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

/** Which file under src/pages each lazily loaded page lives in (App.tsx). The Overview ships with the app. */
const PAGE_FILES: Record<string, string> = {
  Activity: 'ActivityPage', Models: 'Models', Harnesses: 'Harnesses', Projects: 'Projects', Cost: 'Cost', Threads: 'Threads',
  'Agent Trees': 'AgentTrees', 'Tool Calls': 'ToolCalls', 'Quota and Resets': 'Quota', Storage: 'Storage', 'Data Quality': 'DataQuality',
  Settings: 'Settings', Search: 'SearchPage',
};

/**
 * Inlines early.js at the top of index.html with the code files each page needs, so the opened page's code and first
 * data are asked for while the app itself downloads, instead of one after the other.
 */
function earlyData(): Plugin {
  return {
    name: 'runtrace-early-data',
    apply: 'build',
    transformIndexHtml: {
      order: 'post',
      handler(_html, ctx) {
        const bundle = ctx.bundle ?? {};
        const chunks = Object.values(bundle).filter((c) => c.type === 'chunk');
        const entry = chunks.find((c) => c.type === 'chunk' && c.isEntry);
        const shipped = new Set(entry && entry.type === 'chunk' ? [entry.fileName, ...entry.imports] : []);
        const map: Record<string, string[]> = {};
        for (const [page, file] of Object.entries(PAGE_FILES)) {
          const chunk = chunks.find((c) => c.type === 'chunk' && c.facadeModuleId?.replaceAll('\\', '/').endsWith(`/src/pages/${file}.tsx`));
          if (!chunk || chunk.type !== 'chunk') continue;
          const files = new Set<string>();
          const walk = (name: string) => {
            if (files.has(name) || shipped.has(name)) return;
            files.add(name);
            const c = bundle[name];
            if (c && c.type === 'chunk') c.imports.forEach(walk);
          };
          walk(chunk.fileName);
          map[page] = [...files].map((f) => `/${f}`);
        }
        const code = fs.readFileSync(path.resolve(__dirname, 'early.js'), 'utf8');
        return [{ tag: 'script', children: `window.__rtChunks=${JSON.stringify(map)};\n${code}`, injectTo: 'head-prepend' as const }];
      },
    },
  };
}

export default defineConfig({
  plugins: [react(), precompress(), preloadFonts(), earlyData()],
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
  // The integrations page reads the checked-in snippets from ../integrations at build time.
  server: { fs: { allow: ['..'] }, proxy: { '/api': process.env.RUNTRACE_API ?? 'http://127.0.0.1:4310', '/health': process.env.RUNTRACE_API ?? 'http://127.0.0.1:4310' } },
  test: { environment: 'jsdom', setupFiles: ['./src/test-setup.ts'], include: ['src/**/*.test.{ts,tsx}'], restoreMocks: true },
});
