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

// Exercise the deployed binary, not just JS routing: DTS must open at the
// decoder and produce AAC MP4 headers, including 48 kHz / 5.1 input.
const element = (id, payload) => {
    assert(payload.length < 127);
    return Buffer.concat([Buffer.from(id), Buffer.from([0x80 | payload.length]), Buffer.from(payload)]);
};
const video = Buffer.concat([
    element([0xd7], [1]), element([0x83], [1]),
    element([0x86], Buffer.from('V_MPEG4/ISO/AVC')),
    element([0x63, 0xa2], [1, 0x42, 0, 0x1e, 0xff, 0xe0, 0]),
]);
for (const [sourceChannels, outputChannels] of [[2, 2], [6, 6], [6, 2]]) {
    const rate = Buffer.alloc(4);
    rate.writeFloatBE(48000);
    const audio = Buffer.concat([
        element([0xd7], [2]), element([0x83], [2]), element([0x86], Buffer.from('A_DTS')),
        element([0xe1], Buffer.concat([element([0xb5], rate), element([0x9f], [sourceChannels])])),
    ]);
    const header = Buffer.concat([
        element([0x1a, 0x45, 0xdf, 0xa3], []), Buffer.from([0x18, 0x53, 0x80, 0x67, 0xff]),
        element([0x16, 0x54, 0xae, 0x6b], Buffer.concat([element([0xae], video), element([0xae], audio)])),
    ]);
    const input = engine._alloc_memory(header.length);
    const demuxer = engine._demuxer_create(1n, 2n, 1920, 1080, 1000, 0);
    try {
        engine.HEAPU8.set(header, input);
        engine._demuxer_set_transcode_mode(demuxer, true);
        engine._demuxer_set_target_channels(demuxer, outputChannels);
        const segment = engine._demuxer_init(demuxer, input, header.length);
        assert(segment, `DTS ${sourceChannels} -> ${outputChannels} initialization: ` +
            engine.UTF8ToString(engine._demuxer_get_last_error(demuxer)));
        const length = engine._demuxer_get_last_len(demuxer);
        try {
            const init = Buffer.from(engine.HEAPU8.subarray(segment, segment + length));
            const sampleEntry = init.indexOf(Buffer.from('mp4a'));
            assert(sampleEntry >= 0, 'DTS output must use AAC sample entry');
            assert.equal(init.readUInt16BE(sampleEntry + 20), outputChannels);
            assert.equal(init.readUInt32BE(sampleEntry + 28) >>> 16, 48000);
            assert(init.includes(Buffer.from('esds')), 'AAC configuration must be present');
        } finally {
            engine._free_segment(segment, length);
        }
    } finally {
        engine._demuxer_destroy(demuxer);
        engine._free_memory(input, header.length);
    }
}
console.log(JSON.stringify({
    passed: true,
    checks: ['WASM validation', 'module initialization', 'audio timing API',
        'memory allocation', 'demuxer creation', 'empty input error handling',
        'demuxer destruction', 'memory release', 'DTS stereo and 5.1 decoder initialization',
        'DTS stereo downmix initialization', 'DTS to AAC output headers'],
}));
