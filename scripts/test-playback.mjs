import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { runInNewContext } from 'node:vm';
import test from 'node:test';

// Exercise the production queue/lifecycle code without loading Wasm or a
// decoder. Real browser playback is checked separately with the sample file.
const source = (await readFile(new URL('../mkv_lib.js', import.meta.url), 'utf8'))
    .replace(/^import .*;\r?\n/, '').replace(/^export /gm, '');
const { CoreEngine, videoKeyframes, detectAudioEncoderSupport } = runInNewContext(source + '\n({ CoreEngine, videoKeyframes, detectAudioEncoderSupport })', {
    window: {}, console, setInterval, clearInterval, setTimeout, clearTimeout,
    AbortController, DOMException, DataView, Uint8Array,
});
const ranges = entries => ({ length: entries.length,
    start: i => entries[i][0], end: i => entries[i][1] });
const turn = () => new Promise(resolve => setImmediate(resolve));

test('DTS audio selects the AAC transcoding pipeline', async () => {
    const engine = new CoreEngine();
    const video = { codec_string: 'avc1.42001e' };
    const audio = { track_number: 2, codec_id: 'A_DTS', codec_string: 'dts',
        native_mp4: false, sample_rate: 48000, channels: 6 };
    let transcodeMode;
    let encoderTrack;
    engine.demuxer = { setTranscodeMode: value => { transcodeMode = value; } };
    engine._bootAudioEncoder = async track => { encoderTrack = track; };
    engine.log = () => {};
    await engine._configureAudioPipeline(video, audio);
    assert.equal(engine.needsAudioTranscode, true);
    assert.equal(transcodeMode, true);
    assert.equal(encoderTrack, audio);
    engine.videoTrack = video;
    engine.audioTrack = audio;
    assert.match(engine._outputMime(), /mp4a\.40\.2/);
});

function fixture(entries = [[0, 60]], time = 40) {
    const engine = new CoreEngine();
    const video = new EventTarget();
    let clock = time;
    Object.defineProperty(video, 'currentTime', { get: () => clock,
        set: () => { throw new Error('Unexpected automatic seek'); } });
    video.advance = t => { clock = t; video.dispatchEvent(new Event('timeupdate')); };
    engine.video = video;
    engine.mediaSource = Object.assign(new EventTarget(), { readyState: 'open' });
    const buffer = Object.assign(new EventTarget(), { updating: false, buffered: ranges(entries),
        appends: [], removals: [], quota: false,
        appendBuffer(data) {
            this.appends.push(data);
            if (this.quota) throw new DOMException('Full', 'QuotaExceededError');
            this.finish();
        },
        remove(start, end) {
            this.removals.push([start, end]);
            this.buffered = ranges(entries.filter(r => r[1] > end).map(r => [Math.max(r[0], end), r[1]]));
            this.quota = false;
            this.finish();
        },
        finish() {
            assert.equal(this.updating, false, 'SourceBuffer operations must not overlap');
            this.updating = true;
            queueMicrotask(() => { this.updating = false; this.dispatchEvent(new Event('updateend')); });
        },
    });
    engine.sourceBuffer = buffer;
    engine._videoKeyframes = [0, 10, 20, 30, 40, 50].map(time => ({ time, cutoff: time }));
    return { engine, buffer, video };
}

test('read-ahead counts later ranges even when the playhead is in a hole', async () => {
    const { engine } = fixture([[0, 1], [2, 90]], 1.5);
    assert.equal(engine._bufferedAhead(), 0);
    assert.equal(engine._bufferedReadAhead(), 88.5);
    engine.sourceInput = { size: 1000 };
    engine._runStream = () => { throw new Error('Must not keep reading through a gap'); };
    await engine._streamLoop();
});

test('GC coalesces concurrent calls and never removes the same range twice', async () => {
    const { engine, buffer } = fixture();
    const first = engine._runGarbageCollector();
    assert.equal(engine._runGarbageCollector(), first);
    assert.equal(await first, true);
    assert.equal(await engine._runGarbageCollector(), false);
    assert.deepEqual(buffer.removals, [[0, 10]]);
});

test('GC rechecks playback position after waiting behind an append', async () => {
    const { engine, buffer, video } = fixture();
    let release;
    engine._bufferQueue = new Promise(resolve => { release = resolve; });
    const gc = engine._runGarbageCollector();
    video.advance(3);
    release();
    assert.equal(await gc, false);
    assert.deepEqual(buffer.removals, []);
});

test('GC keeps the current long GOP when there is no safe keyframe boundary', async () => {
    const { engine, buffer } = fixture([[0, 90]], 40);
    engine._videoKeyframes = [{ time: 0, cutoff: 0 }, { time: 60, cutoff: 60 }];
    assert.equal(await engine._runGarbageCollector(true), false);
    assert.deepEqual(buffer.removals, []);
});

test('GC does not trust keyframes the browser has already evicted', async () => {
    const { engine, buffer } = fixture([[0, 2], [45, 60]], 40);
    assert.equal(await engine._runGarbageCollector(true), false);
    assert.deepEqual(buffer.removals, []);
});

test('quota evicts played data and retries the exact pending segment', async () => {
    const { engine, buffer } = fixture();
    buffer.quota = true;
    const data = new Uint8Array(8);
    await engine._appendToBuffer(data);
    assert.deepEqual(buffer.removals, [[0, 30]]);
    assert.equal(buffer.appends.length, 2);
    assert(buffer.appends.every(item => item === data));
    assert.equal(engine._bufferTarget, 10);
});

test('startup quota waits without holding the operation queue or dropping the fragment', async () => {
    const { engine, buffer, video } = fixture([[0, 8]], 0);
    buffer.quota = true;
    const pending = engine._appendToBuffer(new Uint8Array(8));
    await turn();
    let ran = false;
    await engine._queueBufferOperation(() => { ran = true; });
    assert(ran);
    assert.equal(buffer.appends.length, 1);
    buffer.quota = false;
    video.advance(0.5);
    await pending;
    assert.equal(buffer.appends.length, 2);
    assert.equal(engine._bufferWaiters.size, 0);
});

test('seek and destruction cancel quota waits without appending stale data', async () => {
    for (const destroying of [false, true]) {
        const { engine, buffer } = fixture([[0, 8]], 0);
        buffer.quota = true;
        engine._streamPromise = engine._appendToBuffer(new Uint8Array(8));
        await turn();
        engine._destroying = destroying;
        await engine._stopStream();
        assert.equal(buffer.appends.length, 1);
        assert.equal(engine._bufferWaiters.size, 0);
    }
});

test('a queued GC from an old stream cannot change new eviction bookkeeping', async () => {
    const { engine, buffer } = fixture();
    const gc = engine._runGarbageCollector();
    ++engine.currentStreamId;
    await gc;
    assert.equal(engine._lastEviction, 0);
    assert.deepEqual(buffer.removals, []);
});

test('non-quota append failures remain errors', async () => {
    const { engine, buffer } = fixture();
    buffer.appendBuffer = () => { throw new DOMException('Bad state', 'InvalidStateError'); };
    await assert.rejects(engine._appendToBuffer(new Uint8Array(8)), { name: 'InvalidStateError' });
});

test('keyframe extraction uses signed composition offsets and the actual video track', () => {
    const u32 = n => { const b = Buffer.alloc(4); b.writeUInt32BE(n >>> 0); return b; };
    const box = (type, ...parts) => { const data = Buffer.concat(parts); return Buffer.concat([u32(data.length + 8), Buffer.from(type), data]); };
    const traf = id => box('traf', box('tfhd', u32(0x20000), u32(id)),
        box('tfdt', u32(0x01000000), u32(0), u32(900000)),
        box('trun', u32(0x01000f01), u32(2), u32(0),
            u32(3000), u32(1), u32(0x02000000), u32(-3000),
            u32(3000), u32(1), u32(0x01010000), u32(3000)));
    const keys = videoKeyframes(box('moof', traf(1), traf(2)));
    assert.equal(keys.length, 1);
    assert.equal(keys[0].time, 897000 / 90000);
    assert.equal(keys[0].cutoff, 897000 / 90000);
});

test('AudioEncoder codec probe reports unavailable and falls back cleanly on rejected configs', async () => {
    const missing = await detectAudioEncoderSupport('avc1.4d401e');
    assert.equal(missing.available, false);
    assert.equal(missing.recommended, null);

    const linuxStyle = runInNewContext(source + '\n({ detectAudioEncoderSupport })', {
        window: {
            MediaSource: { isTypeSupported: mime => !mime.includes('flac') && !mime.includes('mp3') },
        },
        isSecureContext: true,
        AudioEncoder: class {
            static async isConfigSupported(config) {
                if (config.codec === 'mp4a.40.2') throw new DOMException('Unsupported', 'NotSupportedError');
                return { supported: config.codec === 'opus' };
            }
        },
        console, setInterval, clearInterval, setTimeout, clearTimeout,
        AbortController, DOMException, DataView, Uint8Array,
    });
    const probe = await linuxStyle.detectAudioEncoderSupport('avc1.4d401e');
    assert.equal(probe.available, true);
    assert.equal(probe.codecs.aac.encoderSupported2ch, false);
    assert.equal(probe.codecs.opus.encoderSupported2ch, true);
    assert.equal(probe.codecs.opus.playableInMp4, true);
    assert.equal(probe.recommended, 'opus');
});
