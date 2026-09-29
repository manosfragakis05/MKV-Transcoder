const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../mkv_lib.js'), 'utf8')
    .replace(/^import initModule[^\n]*\n/, 'const initModule = async () => globalThis.fakeWasm;\n')
    .replace(/^export /gm, '');
const audioTracks = [
    { track_number: 1, codec_id: 'A_AC3', codec_string: 'ac-3', native_mp4: false },
    { track_number: 2, codec_id: 'A_AAC', codec_string: 'mp4a.40.2', native_mp4: true },
    { track_number: 3, codec_id: 'A_OPUS', codec_string: 'opus', native_mp4: true },
    { track_number: 4, codec_id: 'A_FLAC', codec_string: 'flac', native_mp4: true },
].map(track => ({ ...track, channels: 2, sample_rate: 48000 }));

async function harness(initialTrack = 1, changeTypeMode = 'supported') {
    const events = [];
    const encoders = [];
    let appendedAac = 0;
    const aacPackets = [];
    class Buffer extends EventTarget {
        constructor(mime) {
            super(); this.mime = mime; this.updating = false;
            this.buffered = { length: 1 };
            if (changeTypeMode === 'missing') this.changeType = undefined;
        }
        update(kind) {
            assert.equal(this.updating, false);
            events.push(kind); this.updating = true;
            setImmediate(() => { this.updating = false; events.push(`${kind}:done`); this.dispatchEvent(new Event('updateend')); });
        }
        remove() { this.update('remove'); }
        appendBuffer() { this.update(`append:${this.mime}`); }
        changeType(mime) {
            assert.equal(this.updating, false);
            if (changeTypeMode === 'rejected') throw new DOMException('Unsupported transition', 'NotSupportedError');
            events.push(`change:${mime}`); this.mime = mime;
        }
    }
    class MediaSource extends EventTarget {
        static isTypeSupported() { return true; }
        constructor() { super(); this.readyState = 'open'; this.duration = 40; }
        addSourceBuffer(mime) { events.push(`add:${mime}`); return new Buffer(mime); }
        removeSourceBuffer() { events.push('removeSourceBuffer'); }
    }
    class Encoder {
        static async isConfigSupported(config) { return { supported: true, config }; }
        constructor(callbacks) { this.callbacks = callbacks; this.state = 'unconfigured'; encoders.push(this); }
        configure(config) { this.config = config; this.state = 'configured'; }
        close() { this.state = 'closed'; }
    }
    const context = vm.createContext({ window: { MediaSource }, navigator: {},
        AudioEncoder: Encoder, console: { log() {}, warn() {}, error() {} },
        Uint8Array, Float32Array, TextEncoder, AbortController, DOMException,
        fakeWasm: { _demuxer_set_target_channels() {}, _free_memory() {},
            HEAPU8: new Uint8Array(16384), _alloc_memory: () => 1024,
            _demuxer_append_aac(ptr, data, length, pts, duration) { appendedAac++; aacPackets.push({ pts, duration }); } },
    });
    const { CoreEngine, MKVPlayer, ensureWasm } = vm.runInContext(source + '\n({ CoreEngine, MKVPlayer, ensureWasm })', context);
    await ensureWasm();
    const engine = new CoreEngine();
    engine.videoTrack = { codec_string: 'avc1.640028' };
    engine.audioTracks = audioTracks;
    engine.audioTrack = audioTracks[initialTrack - 1];
    engine._createDemuxer = () => ({ ptr: 1, setTranscodeMode(mode) { this.transcode = mode; },
        destroy() { this.ptr = 0; events.push('destroy'); },
        reset() { events.push('reset'); },
        init() { events.push('init'); return new Uint8Array([1]); },
    });
    engine.demuxer = engine._createDemuxer();
    await engine._configureAudioPipeline(engine.videoTrack, engine.audioTrack);
    engine.video = { currentTime: 10.04, paused: false,
        pause() { this.paused = true; }, async play() { events.push('play'); this.paused = false; },
    };
    engine.mediaSource = new MediaSource();
    engine._sourceBufferMime = engine._outputMime();
    engine.sourceBuffer = engine.mediaSource.addSourceBuffer(engine._sourceBufferMime);
    engine.initialHeaderData = new Uint8Array([1]);
    engine.cueMap = [{ time: 0, offset: 10 }, { time: 10, offset: 1010 }, { time: 20, offset: 2010 }];
    engine.firstClusterOffset = 110;
    engine.segmentPayloadStart = 100;
    engine._streamLoop = () => events.push('stream');
    engine._bufferedAhead = () => 0;
    const player = new MKVPlayer(engine.video);
    player.engine = engine;
    events.length = 0;
    return { engine, player, events, encoders, aacPackets, appendedAac: () => appendedAac };
}

for (const from of [1, 2, 3, 4]) {
    for (const to of [1, 2, 3, 4].filter(id => id !== from)) {
        test(`audio transition ${audioTracks[from - 1].codec_id} -> ${audioTracks[to - 1].codec_id}`, async () => {
            const h = await harness(from);
            const oldEncoder = h.engine.audioEncoder;
            const oldMime = h.engine._sourceBufferMime;
            const switching = h.player.setAudioTrack(to);
            assert.equal(typeof switching.then, 'function');
            await switching;
            const mime = h.engine._outputMime();
            assert.equal(h.engine.sourceBuffer.mime, mime);
            assert.equal(h.engine._sourceBufferMime, mime);
            assert.equal(h.engine.needsAudioTranscode, to === 1);
            assert.equal(h.engine.audioEncoder?.state || 'none', to === 1 ? 'configured' : 'none');
            if (oldEncoder) {
                assert.equal(oldEncoder.state, 'closed');
                // Late WebCodecs callbacks must not reach the replacement demuxer.
                oldEncoder.callbacks.output({});
                oldEncoder.callbacks.error(new Error('obsolete encoder'));
                assert.equal(h.appendedAac(), 0);
                assert.equal(h.engine._encoderError, null);
            }
            if (mime !== oldMime) {
                assert(h.events.indexOf('remove:done') < h.events.indexOf(`change:${mime}`));
                assert(h.events.indexOf(`change:${mime}`) < h.events.indexOf(`append:${mime}`));
            } else assert(!h.events.some(event => event.startsWith('change:')));
            assert.equal(h.engine.currentOffset, to === 3 ? 110 : 1110);
            assert.equal(h.engine.video.currentTime, 10.04);
            assert.equal(h.engine.video.paused, false);
            assert(h.events.indexOf(`append:${mime}:done`) < h.events.indexOf('stream'));
        });
    }
}

for (const mode of ['missing', 'rejected']) {
    test(`recreates SourceBuffer when changeType is ${mode}`, async () => {
        const h = await harness(1, mode);
        const oldBuffer = h.engine.sourceBuffer;
        await h.player.setAudioTrack(3);
        assert.notEqual(h.engine.sourceBuffer, oldBuffer);
        assert.equal(h.engine.sourceBuffer.mime, h.engine._outputMime());
        assert(h.events.includes('removeSourceBuffer'));
        assert.equal(h.engine._streamError, null);
    });
}

test('failed codec changes reject the public promise and do not restart playback', async () => {
    const h = await harness();
    h.engine.sourceBuffer.changeType = () => { throw new DOMException('Buffer unavailable', 'InvalidStateError'); };
    await assert.rejects(h.player.setAudioTrack(3), { name: 'InvalidStateError' });
    assert.equal(h.engine.video.paused, true);
    assert.equal(h.engine.isSeeking, false);
    assert(!h.events.includes('stream'));
    assert(!h.events.includes('play'));
    assert(h.engine._streamError);
});

test('Opus seeks include preroll and honor longer declared warm-up', async () => {
    const h = await harness(3);
    await h.engine._onSeeking(true);
    assert.equal(h.engine.currentOffset, 110);
    assert(h.events.includes('reset'));
    h.engine.audioTrack = { ...h.engine.audioTrack, seek_pre_roll_ns: 500_000_000 };
    assert.equal(h.engine._audioSeekOffset(10.4), 110);
    assert.equal(h.engine._audioSeekOffset(10.6), 1110);
});

test('FLAC seeks honor metadata without an invented Opus delay', async () => {
    const h = await harness(4);
    await h.engine._onSeeking(true);
    assert.equal(h.engine.currentOffset, 1110);
    h.engine.audioTrack = { ...h.engine.audioTrack, codec_delay_ns: 100_000_000 };
    assert.equal(h.engine._audioSeekOffset(10.04), 110);
});

test('AAC output retains negative priming timestamps and trims encoded tail padding', async () => {
    const h = await harness();
    h.engine._audioPcmEndDts = 648;
    const chunk = samples => ({ timestamp: samples * 1e6 / 48000,
        duration: 1024 * 1e6 / 48000, byteLength: 2, copyTo() {} });
    const output = h.engine.audioEncoder.callbacks.output;
    output(chunk(-1024)); output(chunk(0)); output(chunk(1024));
    assert.deepEqual(h.aacPackets, [{ pts: -1024n, duration: 1024 }, { pts: 0n, duration: 648 }]);
});

test('switching while paused preserves the paused state', async () => {
    const h = await harness();
    h.engine.video.paused = true;
    await h.player.setAudioTrack(4);
    assert.equal(h.engine.video.paused, true);
    assert(!h.events.includes('play'));
});

test('native trimming retry waits for the old stream without deadlocking', async () => {
    const h = await harness(3);
    delete h.engine._streamLoop;
    h.engine.sourceInput = { size: 100 };
    const failure = Object.assign(new Error('Requires PCM trim'), { requiresAudioTranscode: true });
    h.engine._runStream = async () => { throw failure; };
    let retried;
    h.engine._retryAudioAsAac = reason => retried = (async () => {
        assert.equal(reason, failure);
        await h.engine._stopStream();
        h.events.push('retry');
    })();
    await h.engine._streamLoop();
    await retried;
    assert(h.events.includes('retry'));
    h.engine.isRecording = true;
    h.events.length = 0;
    await h.engine._streamLoop();
    assert(!h.events.includes('retry'));
    assert.equal(h.engine._streamError, failure);
});
