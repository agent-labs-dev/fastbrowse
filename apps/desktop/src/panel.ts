// Re-exported for `renderer.ts` type-checking; `scripts/build.mjs` copies the compiled pure-JS panel module from
// `fastbrowse/electron/panel` into `dist/panel.js` so the unbundled sandboxed renderer runs under `script-src 'self'`.
export * from 'fastbrowse/electron/panel';
