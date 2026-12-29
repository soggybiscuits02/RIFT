// Minimal Node WASI preview1 runner. Usage: node run_wasi.js <file.wasm>
const fs = require('fs');
const { WASI } = require('wasi');
const wasi = new WASI({ version: 'preview1', args: process.argv.slice(3) });
(async () => {
  const bytes = fs.readFileSync(process.argv[2]);
  const { instance } = await WebAssembly.instantiate(bytes, { wasi_snapshot_preview1: wasi.wasiImport });
  process.exitCode = wasi.start(instance);
})().catch(e => { console.error(e); process.exit(1); });
