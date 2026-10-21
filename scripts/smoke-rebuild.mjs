import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const directory = resolve(process.argv[2] || 'dist');
const wasmBinary = new Uint8Array(await readFile(resolve(directory, 'streaming_engine.wasm')));
assert(WebAssembly.validate(wasmBinary), 'Generated WASM must validate');
const { default: initialize } = await import(pathToFileURL(resolve(directory, 'streaming-engine.js')));
const engine = await initialize({ wasmBinary });
assert.equal(engine._demuxer_audio_timing_version(), 1);
const memory = engine._alloc_memory(128);
assert(memory > 0, 'Engine allocator must return a valid pointer');
try {
    const demuxer = engine._demuxer_create(1n, 2n, 1920, 1080, 1000, 0);
    assert(demuxer > 0, 'Engine must create a demuxer');
    try {
        assert.equal(engine._demuxer_init(demuxer, memory, 0), 0,
            'Empty input must fail initialization without trapping');
        const error = engine._demuxer_get_last_error(demuxer);
        assert(error > 0, 'Empty input must return an error message');
        assert(engine.UTF8ToString(error).length > 0);
    } finally {
        engine._demuxer_destroy(demuxer);
    }
} finally {
    engine._free_memory(memory, 128);
}
console.log(JSON.stringify({
    passed: true,
    checks: ['WASM validation', 'module initialization', 'audio timing API',
        'memory allocation', 'demuxer creation', 'empty input error handling',
        'demuxer destruction', 'memory release'],
}));
