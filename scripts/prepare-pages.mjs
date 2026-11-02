import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

// Publish the compiled engine without committing Cargo's build cache.
// An optional directory can point to another production build, such as dist/.
const root = fileURLToPath(new URL('../', import.meta.url));
const source = resolve(root, process.argv[2] || 'streaming-engine/target/wasm32-unknown-emscripten/release');
const destination = new URL('../runtime/', import.meta.url);
const names = ['streaming-engine.js', 'streaming_engine.wasm'];
const files = await Promise.all(names.map(name => readFile(resolve(source, name))));
if (!WebAssembly.validate(files[1])) {
    throw new Error('The compiled engine is not valid WebAssembly. Rebuild before publishing.');
}
await mkdir(destination, { recursive: true });
for (let i = 0; i < names.length; i++) {
    await writeFile(new URL(names[i], destination), files[i]);
    console.log(`Prepared runtime/${names[i]} (${files[i].length} bytes)`);
}
console.log('Commit runtime/ together with index.html, mkv_lib.js, and .nojekyll for GitHub Pages.');
