const assert = require('node:assert/strict');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { test } = require('node:test');

// Exercise the actual release artifact and its FFI, including a keyframe larger
// than the parsing and segment byte budgets. No decoder or browser is mocked.
test('release Wasm preserves media across slices and emits budgeted segments', async () => {
    const url = pathToFileURL(path.join(__dirname,
        '../streaming-engine/target/wasm32-unknown-emscripten/release/streaming-engine.js'));
    const { default: init } = await import(url);
    const wasm = await init();
    assert.equal(typeof wasm._demuxer_should_emit_segment, 'function');
    const element = (id, payload) => {
        const size = Buffer.alloc(4);
        size.writeUInt32BE(0x10000000 + payload.length);
        return Buffer.concat([Buffer.from(id), size, payload]);
    };
    const duration = Buffer.alloc(4);
    duration.writeUInt32BE(40_000_000);
    const track = Buffer.concat([
        element([0xd7], Buffer.from([1])), element([0x83], Buffer.from([1])),
        element([0x86], Buffer.from('V_MPEG4/ISO/AVC')),
        element([0x23, 0xe3, 0x83], duration),
        element([0x63, 0xa2], Buffer.from([1, 0x42, 0, 0x1e, 0xff, 0xe0, 0])),
    ]);
    const header = Buffer.concat([
        element([0x1a, 0x45, 0xdf, 0xa3], Buffer.alloc(0)),
        Buffer.from([0x18, 0x53, 0x80, 0x67, 0xff]),
        element([0x16, 0x54, 0xae, 0x6b], element([0xae], track)),
    ]);
    const frames = Array.from({ length: 91 }, (_, i) =>
        Buffer.alloc(i === 0 ? 4 * 1024 * 1024 + 1 : 7000, i));
    const blocks = frames.map((payload, i) => element([0xa3], Buffer.concat([
        Buffer.from([0x81, (i * 40) >> 8, (i * 40) & 255, i === 0 ? 0x80 : 0]), payload,
    ])));
    const input = Buffer.concat([Buffer.from([0x1f, 0x43, 0xb6, 0x75, 0xff]),
        element([0xe7], Buffer.from([0])), ...blocks]);
    const capacity = 256 * 1024;
    const inputPtr = wasm._alloc_memory(capacity);
    const demuxer = wasm._demuxer_create(1n, 0n, 1920, 1080, 0, 0);
    const takeResult = ptr => {
        assert(ptr);
        const length = wasm._demuxer_get_last_len(demuxer);
        const bytes = Buffer.from(wasm.HEAPU8.subarray(ptr, ptr + length));
        wasm._free_segment(ptr, length);
        return bytes;
    };
    const checkError = () => {
        const ptr = wasm._demuxer_get_last_error(demuxer);
        assert.equal(ptr ? wasm.UTF8ToString(ptr) : '', '');
    };
    const segments = [];
    try {
        wasm._demuxer_set_transcode_mode(demuxer, false);
        wasm.HEAPU8.set(header, inputPtr);
        takeResult(wasm._demuxer_init(demuxer, inputPtr, header.length));
        checkError();
        let offset = 0;
        let step = 0;
        const sizes = [1, 2, 7, 65536, capacity];
        while (offset < input.length) {
            const bytes = input.subarray(offset, offset + sizes[step++ % sizes.length]);
            wasm.HEAPU8.set(bytes, inputPtr);
            offset += bytes.length;
            wasm._demuxer_parse_chunk(demuxer, inputPtr, bytes.length, offset === input.length);
            checkError();
            if (wasm._demuxer_should_emit_segment(demuxer, 30, 1000, 4 * 1024 * 1024))
                segments.push(takeResult(wasm._demuxer_get_mp4_segment(demuxer)));
        }
        wasm._demuxer_parse_chunk(demuxer, inputPtr, 0, true);
        checkError();
        segments.push(takeResult(wasm._demuxer_get_mp4_segment(demuxer)));
        assert(segments.length >= 3);
        const payloads = [];
        let sampleCount = 0;
        const visitBoxes = bytes => {
            for (let offset = 0; offset < bytes.length;) {
                const size = bytes.readUInt32BE(offset);
                assert(size >= 8 && offset + size <= bytes.length);
                const type = bytes.toString('ascii', offset + 4, offset + 8);
                const payload = bytes.subarray(offset + 8, offset + size);
                if (type === 'moof' || type === 'traf') visitBoxes(payload);
                if (type === 'trun') sampleCount += payload.readUInt32BE(4);
                if (type === 'mdat') payloads.push(payload);
                offset += size;
            }
        };
        segments.forEach(visitBoxes);
        assert.equal(sampleCount, frames.length);
        assert.deepEqual(Buffer.concat(payloads), Buffer.concat(frames));
        assert.equal(wasm._demuxer_should_emit_segment(demuxer, 1, 1, 1), 0);
        wasm._demuxer_reset(demuxer);
        assert.equal(wasm._demuxer_should_emit_segment(demuxer, 1, 1, 1), 0);
    } finally {
        wasm._demuxer_destroy(demuxer);
        wasm._free_memory(inputPtr, capacity);
    }
});
