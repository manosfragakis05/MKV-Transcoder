const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../mkv_lib.js'), 'utf8')
    .replace(/^import initModule[^\n]*\n/, 'const initModule = async () => ({});\n')
    .replace(/^export /gm, '');

function harness({ size, readSize = size, parseMs = 0, emitBytes = Infinity, onYield } = {}) {
    let now = 0;
    const yields = [];
    const input = Uint8Array.from({ length: size }, (_, i) => i % 251);
    const accepted = [];
    const calls = [];
    const requests = [];
    let stagedBytes = 0;
    let engine;
    class Channel {
        constructor() {
            this.port1 = { close() {} };
            this.port2 = { close() {}, postMessage: () => setImmediate(() => {
                yields.push(engine.currentOffset);
                onYield?.(engine);
                this.port1.onmessage();
            }) };
        }
    }
    const context = vm.createContext({ window: { MediaSource: class {} },
        File: class {}, TextEncoder, Uint8Array, Float32Array, AbortController,
        DOMException, MessageChannel: Channel, console, setTimeout, clearTimeout,
        performance: { now: () => now } });
    const api = vm.runInContext(source + '\n({ CoreEngine, MKVFetcher })', context);
    engine = new api.CoreEngine();
    engine.sourceInput = { size, async *stream(start, end) {
        requests.push([start, end]);
        for (let offset = start; offset < end; offset += readSize)
            yield input.subarray(offset, Math.min(offset + readSize, end));
    } };
    engine.demuxer = {
        parse_chunk(bytes, final) {
            calls.push({ start: engine.currentOffset, length: bytes.length, final });
            if (bytes.length) accepted.push(bytes.slice());
            stagedBytes += bytes.length;
            now += parseMs;
            return 0; // Native/audio-heavy streams need not stage any video.
        },
        should_emit_segment: () => stagedBytes >= emitBytes,
        get_mp4_segment() {
            const segment = new Uint8Array(stagedBytes ? 32 : 0);
            stagedBytes = 0;
            return segment;
        },
    };
    engine.mediaSource = { readyState: 'open', endOfStream() {} };
    engine._queueBufferOperation = async action => action({ appendBuffer() {} });
    engine._bufferedAhead = () => 0;
    engine._alignStartupPosition = () => false;
    return { engine, input, accepted, calls, yields, requests, context, ...api };
}

test('large native chunks yield with bounded calls, preserve bytes and finalize only at EOF', async () => {
    const h = harness({ size: 3 * 1024 * 1024 + 17 });
    await h.engine._runStream(h.engine.currentStreamId);
    assert.deepEqual(Buffer.concat(h.accepted), Buffer.from(h.input));
    assert(h.calls.every(call => call.length <= 256 * 1024));
    assert(h.yields.length >= 3);
    assert(h.yields[0] <= 1024 * 1024);
    assert(h.calls.filter(call => call.final).every(call => call.start + call.length === h.input.length));
    assert.equal(h.engine._eof, true);
    assert.equal(h.engine.getPerformanceStats().parsedBytes, h.input.length);
});

test('time budget persists across many immediately resolved small reads', async () => {
    const h = harness({ size: 12 * 1024, readSize: 1024, parseMs: 1 });
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.yields[0], 4 * 1024);
    assert.equal(h.engine.getPerformanceStats().maxParseMs, 1);
    assert.deepEqual(Buffer.concat(h.accepted), Buffer.from(h.input));
});

test('seek/stop during yield prevents further parsing and finalization', async () => {
    const h = harness({ size: 3 * 1024 * 1024, onYield: engine => ++engine.currentStreamId });
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.engine.currentOffset, 1024 * 1024);
    assert.equal(h.engine._eof, false);
    assert(!h.calls.some(call => call.final));
});

test('transcoding drains audio before segment checks and shares the parsing budget', async () => {
    const h = harness({ size: 12 * 1024, readSize: 1024, parseMs: 1, emitBytes: 1024 });
    h.engine.needsAudioTranscode = true;
    let drainedOffset = 0;
    h.engine._drainAudio = async () => { drainedOffset = h.engine.currentOffset; };
    h.engine.demuxer.should_emit_segment = () => {
        assert.equal(drainedOffset, h.engine.currentOffset);
        return true;
    };
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.yields[0], 4 * 1024);
    assert.equal(h.engine.getPerformanceStats().segments, 12);
});

test('recording progress callbacks report each percentage only once', async () => {
    const h = harness({ size: 1200, readSize: 1 });
    h.engine.isRecording = true;
    h.engine.diskStream = { async write() {} };
    const progress = [];
    h.engine.onDownloadProgress = percent => progress.push(percent);
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(new Set(progress).size, progress.length);
    assert.equal(progress.at(-1), 100);
});

test('buffer pause within a reader chunk resumes without dropping or duplicating bytes', async () => {
    const h = harness({ size: 2 * 1024 * 1024 + 11, emitBytes: 256 * 1024 });
    let ahead = 0;
    h.engine._bufferedAhead = () => ahead;
    h.engine._appendToBuffer = async () => { ahead = 30; };
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.engine.currentOffset, 256 * 1024);
    assert.equal(h.engine._eof, false);
    ahead = 0;
    h.engine._appendToBuffer = async () => {};
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.requests[1][0], 256 * 1024);
    assert.deepEqual(Buffer.concat(h.accepted), Buffer.from(h.input));
    assert.equal(h.engine._eof, true);
});

test('HTTP ranges remain capped even when seek cues are sparse', () => {
    const { engine } = harness({ size: 1 });
    engine.sourceInput.size = 1024 ** 3;
    engine.cueMap = [{ time: 0, offset: 0 }, { time: 300, offset: 900 * 1024 * 1024 }];
    assert.equal(engine._getOptimalChunkBoundary(123, 0), 123 + 2 * 1024 * 1024);
    assert.equal(engine._getOptimalChunkBoundary(123, 5), 123 + 6 * 1024 * 1024);
    assert.equal(engine._getOptimalChunkBoundary(123, 20), 123 + 9 * 1024 * 1024);
    engine.isRecording = true;
    assert.equal(engine._getOptimalChunkBoundary(123, 0), 123 + 30 * 1024 * 1024);
});

test('EOF learned after the last body read still finalizes the parser', async () => {
    const h = harness({ size: 1031 });
    h.engine.sourceInput.size = Infinity;
    h.engine.sourceInput.stream = async function* () {
        yield h.input;
        this.size = h.input.length;
    };
    await h.engine._runStream(h.engine.currentStreamId);
    assert.equal(h.calls[0].final, false);
    assert.equal(h.calls.at(-1).length, 0);
    assert.equal(h.calls.at(-1).final, true);
    assert.equal(h.engine._eof, true);
});

test('fetch counters distinguish HTTP requests, body reads and early stops', async () => {
    const h = harness({ size: 1 });
    let cancelled = 0;
    h.context.fetch = async (_, options) => {
        assert.equal(options.headers.Range, 'bytes=0-11');
        let reads = 0;
        return { status: 206, ok: true, headers: new Headers({ 'content-range': 'bytes 0-11/12' }),
            body: { getReader: () => ({
                async read() { return ++reads <= 3 ? { value: new Uint8Array(4), done: false } : { done: true }; },
                async cancel() { cancelled++; }, releaseLock() {},
            }) } };
    };
    const fetcher = new h.MKVFetcher('https://example.test/video');
    for await (const chunk of fetcher.stream(0, 12)) {
        assert.equal(chunk.length, 4);
        break;
    }
    assert.equal(fetcher.stats.rangeRequests, 1);
    assert.equal(fetcher.stats.streamReads, 1);
    assert.equal(fetcher.stats.streamBytesRead, 4);
    assert.equal(fetcher.stats.earlyRangeStops, 1);
    assert.equal(cancelled, 1);
    await fetcher.read(0, 12);
    assert.equal(fetcher.stats.rangeRequests, 2);
    assert.equal(fetcher.stats.streamReads, 4);
    assert.equal(fetcher.stats.earlyRangeStops, 1);
});
