import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

// With MKV_ENGINE_TEST=1 in the environment:
// cargo test --offline --release --target wasm32-unknown-emscripten --no-run
// prints the test module to pass here. Emscripten's modularized ES output
// needs explicit initialization; executing the module alone runs no tests.
if (!process.argv[2]) throw new Error('Pass the generated Rust test .js module path.');
const path = resolve(process.argv[2]);
const { default: initialize } = await import(pathToFileURL(path));
const module = await initialize({ wasmBinary: new Uint8Array(await readFile(path.replace(/\.js$/, '.wasm'))),
    arguments: ['--test-threads=1', ...process.argv.slice(3)] });
if (typeof module._main !== 'function') throw new Error('Test module lacks _main; rebuild with MKV_ENGINE_TEST=1.');
