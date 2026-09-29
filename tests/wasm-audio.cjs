const assert = require('node:assert/strict');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { test } = require('node:test');

let loading;
const load = () => loading ||= import(pathToFileURL(path.join(__dirname,
    '../streaming-engine/target/wasm32-unknown-emscripten/release/streaming-engine.js')))
    .then(({ default: init }) => init());
const element = (id, data) => {
    const size = Buffer.alloc(4);
    size.writeUInt32BE(0x10000000 + data.length);
    return Buffer.concat([Buffer.from(id), size, data]);
};
const uint = value => { const bytes = Buffer.alloc(8); bytes.writeBigUInt64BE(BigInt(value)); return bytes; };
const sint = value => { const bytes = Buffer.alloc(8); bytes.writeBigInt64BE(BigInt(value)); return bytes; };
function header(codec, privateData, delay = 0) {
    const video = Buffer.concat([
        element([0xd7], Buffer.from([1])), element([0x83], Buffer.from([1])),
        element([0x86], Buffer.from('V_MPEG4/ISO/AVC')),
        element([0x63, 0xa2], Buffer.from([1, 0x42, 0, 0x1e, 0xff, 0xe0, 0])),
    ]);
    const rate = Buffer.alloc(8); rate.writeDoubleBE(44100); // Codec headers must override this.
    const audio = Buffer.concat([
        element([0xd7], Buffer.from([2])), element([0x83], Buffer.from([2])),
        element([0x86], Buffer.from(codec)), element([0x63, 0xa2], privateData),
        element([0x56, 0xaa], uint(delay)), element([0x56, 0xbb], uint(80_000_000)),
        element([0xe1], element([0xb5], rate)),
    ]);
    return Buffer.concat([element([0x1a, 0x45, 0xdf, 0xa3], Buffer.alloc(0)),
        Buffer.from([0x18, 0x53, 0x80, 0x67, 0xff]),
        element([0x16, 0x54, 0xae, 0x6b], Buffer.concat([element([0xae], video), element([0xae], audio)]))]);
}
function cluster(packet, ms = 0, padding = 0) {
    const block = Buffer.concat([Buffer.from([0x82, 0, 0, 0x80]), packet]);
    const media = padding ? element([0xa0], Buffer.concat([
        element([0xa1], block), element([0x75, 0xa2], sint(padding)),
    ])) : element([0xa3], block);
    return element([0x1f, 0x43, 0xb6, 0x75], Buffer.concat([element([0xe7], uint(ms)), media]));
}
const opusHead = Buffer.concat([Buffer.from('OpusHead'),
    Buffer.from([1, 2, 0x38, 1, 0x44, 0xac, 0, 0, 0, 0, 0])]);
const opusSilence = Buffer.from([0xf8, 0xff, 0xfe]); // 20 ms CELT silence.
function crc(data, bits, polynomial) {
    let result = 0;
    for (const byte of data) {
        result ^= byte << (bits - 8);
        for (let bit = 0; bit < 8; bit++) result = ((result << 1) ^
            (result & (1 << (bits - 1)) ? polynomial : 0)) & ((1 << bits) - 1);
    }
    return result;
}
function flacSilence() {
    // Valid constant mono, 16-bit, 1024-sample frame with CRC-8/CRC-16.
    const frameHeader = Buffer.from([0xff, 0xf8, 0xa0, 0x08, 0]);
    const frame = Buffer.concat([frameHeader, Buffer.from([crc(frameHeader, 8, 7), 0, 0, 0])]);
    const footer = Buffer.alloc(2); footer.writeUInt16BE(crc(frame, 16, 0x8005));
    const privateData = Buffer.alloc(42);
    privateData.write('fLaC'); privateData[4] = 0x80; privateData[7] = 34;
    privateData.writeUInt16BE(1024, 8); privateData.writeUInt16BE(1024, 10);
    privateData[18] = 0x0b; privateData[19] = 0xb8; privateData[20] = 0; privateData[21] = 0xf0;
    return { packet: Buffer.concat([frame, footer]), privateData };
}
async function demux(codec, privateData, delay, transcode, action) {
    const wasm = await load();
    assert.equal(wasm._demuxer_audio_timing_version(), 1);
    const ptr = wasm._demuxer_create(1n, 2n, 1280, 720, 0, 0);
    const inputPtr = wasm._alloc_memory(65536);
    const error = () => {
        const errorPtr = wasm._demuxer_get_last_error(ptr);
        return errorPtr ? wasm.UTF8ToString(errorPtr) : '';
    };
    const take = result => {
        assert(result, error());
        const length = wasm._demuxer_get_last_len(ptr);
        const data = Buffer.from(wasm.HEAPU8.subarray(result, result + length));
        wasm._free_segment(result, length);
        return data;
    };
    try {
        const input = header(codec, privateData, delay);
        wasm._demuxer_set_transcode_mode(ptr, transcode);
        wasm.HEAPU8.set(input, inputPtr);
        const jsonPtr = wasm._get_mkv_info_fast_json(inputPtr, input.length);
        const info = JSON.parse(wasm.UTF8ToString(jsonPtr));
        wasm._free_string(jsonPtr);
        const init = take(wasm._demuxer_init(ptr, inputPtr, input.length));
        await action({ init, info, error,
            parse(bytes) {
                wasm.HEAPU8.set(bytes, inputPtr);
                wasm._demuxer_parse_chunk(ptr, inputPtr, bytes.length, true);
            },
            decode() {
                const samples = wasm._demuxer_decode_next_audio_frame(ptr);
                assert(samples >= 0, `FFmpeg decoder error: ${samples}`);
                return { samples, dts: Number(wasm._demuxer_get_last_audio_dts(ptr)) };
            },
            segment: () => take(wasm._demuxer_get_mp4_segment(ptr)),
            aac(pts, duration) {
                wasm.HEAPU8.set([1, 2], inputPtr);
                wasm._demuxer_append_aac(ptr, inputPtr, 2, BigInt(pts), duration);
            },
            reset: () => wasm._demuxer_reset(ptr),
        });
    } finally { wasm._demuxer_destroy(ptr); wasm._free_memory(inputPtr, 65536); }
}

test('native Opus carries delay, shortened tail duration and roll recovery across fragments', async () => {
    await demux('A_OPUS', opusHead, 6_500_000, false, d => {
        const audio = d.info.tracks.find(track => track.track_type === 'audio');
        assert.equal(audio.sample_rate, 48000);
        assert.equal(audio.codec_delay_ns, 6_500_000);
        assert.equal(audio.seek_pre_roll_ns, 80_000_000);
        const elst = d.init.indexOf('elst');
        assert(elst > 0);
        assert.equal(d.init.readBigUInt64BE(elst + 20), 312n);
        d.parse(cluster(opusSilence));
        d.parse(cluster(opusSilence, 20, 5_000_000));
        assert.equal(d.error(), '');
        const fragment = d.segment();
        const trun = fragment.indexOf('trun');
        assert.equal(fragment.readUInt32BE(trun + 16), 960);
        assert.equal(fragment.readUInt32BE(trun + 24), 720);
        const sgpd = fragment.indexOf('sgpd');
        assert.equal(fragment.readInt16BE(sgpd + 20), 0);
        assert.equal(fragment.readInt16BE(sgpd + 22), -1);
        d.parse(cluster(opusSilence, 35));
        const next = d.segment();
        assert.equal(next.readInt16BE(next.indexOf('sgpd') + 20), -2);
        d.reset();
        d.parse(cluster(opusSilence, 1000));
        const seek = d.segment();
        assert.equal(seek.readInt16BE(seek.indexOf('sgpd') + 20), 0);
    });
});

test('real Opus decoding applies priming once, trims padding and recovers timestamps after reset', async () => {
    await demux('A_OPUS', opusHead, 6_500_000, true, d => {
        d.parse(cluster(opusSilence));
        assert.equal(d.error(), '');
        assert.deepEqual(d.decode(), { samples: 648, dts: 0 });
        d.parse(cluster(opusSilence, 20, 5_000_000));
        assert.deepEqual(d.decode(), { samples: 720, dts: 648 });
        d.reset();
        d.parse(cluster(opusSilence, 1000));
        assert.deepEqual(d.decode(), { samples: 648, dts: 48000 });
        d.parse(cluster(opusSilence, 1020));
        assert.deepEqual(d.decode(), { samples: 960, dts: 48648 });
    });
});

test('native leading Opus padding requests conversion; PCM conversion honors it', async () => {
    await demux('A_OPUS', opusHead, 6_500_000, false, d => {
        d.parse(cluster(opusSilence, 0, -5_000_000));
        assert.match(d.error(), /^Native audio trimming requires AAC conversion:/);
    });
    await demux('A_OPUS', opusHead, 6_500_000, true, d => {
        d.parse(cluster(opusSilence, 0, -5_000_000));
        assert.equal(d.error(), '');
        assert.deepEqual(d.decode(), { samples: 408, dts: 240 });
    });
});

test('FLAC uses STREAMINFO and routes padded packets to PCM for sample trimming', async () => {
    const { privateData, packet } = flacSilence();
    await demux('A_FLAC', privateData, 0, false, d => {
        const audio = d.info.tracks.find(track => track.track_type === 'audio');
        assert.equal(audio.sample_rate, 48000);
        assert.equal(audio.channels, 1);
        d.parse(cluster(packet, 0, 5_000_000));
        assert.match(d.error(), /^Native audio trimming requires AAC conversion:/);
    });
    await demux('A_FLAC', privateData, 0, true, d => {
        d.parse(cluster(packet, 0, 5_000_000));
        assert.equal(d.error(), '');
        assert.deepEqual(d.decode(), { samples: 784, dts: 0 });
        d.reset();
        d.parse(cluster(packet, 2000));
        assert.deepEqual(d.decode(), { samples: 1024, dts: 96000 });
    });
});

test('AAC timing FFI preserves priming offsets and the trimmed final duration', async () => {
    await demux('A_OPUS', opusHead, 6_500_000, true, d => {
        d.aac(-1024, 1024);
        d.aac(0, 648);
        const fragment = d.segment();
        const trun = fragment.indexOf('trun');
        assert.deepEqual(fragment.subarray(trun + 4, trun + 8), Buffer.from([1, 0, 0x0b, 1]));
        assert.equal(fragment.readInt32BE(trun + 24), -1024);
        assert.equal(fragment.readUInt32BE(trun + 28), 648);
    });
});
