const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');

const source = fs.readFileSync(path.join(__dirname, '../mkv_lib.js'), 'utf8')
    .replace(/^import initModule[^\n]*\n/, 'const initModule = async () => globalThis.fakeWasm;\n')
    .replace(/^export /gm, '');

async function harness() {
    const pending = [];
    class Cue {
        constructor(startTime, endTime, text) { Object.assign(this, { startTime, endTime, text }); }
    }
    class MediaSource {
        constructor() { this.readyState = 'open'; }
        addEventListener() {}
        removeEventListener() {}
        removeSourceBuffer() {}
    }
    const context = vm.createContext({ window: { MediaSource }, console,
        fakeWasm: {
            _demuxer_get_subtitle_count: () => pending.length,
            _demuxer_pull_subtitles_json: () => JSON.stringify(pending.splice(0)),
            UTF8ToString: json => json,
            _free_string() {},
        },
        URL: { createObjectURL: () => 'blob:replacement', revokeObjectURL() {} },
        VTTCue: Cue, Uint8Array, Float32Array,
    });
    const { CoreEngine, ensureWasm } = vm.runInContext(source + '\n({ CoreEngine, ensureWasm })', context);
    await ensureWasm();
    const engine = new CoreEngine();
    const tracks = ['showing', 'hidden'].map(mode => ({ mode, cues: [],
        addCue(cue) { this.cues.push(cue); },
        removeCue(cue) { this.cues.splice(this.cues.indexOf(cue), 1); },
    }));
    engine.textTracks = Object.fromEntries(tracks.map((htmlTrack, i) =>
        [i + 3, { htmlTrack, codec: 'S_TEXT/UTF8' }]));
    engine.subtitleTracks = [{ track_number: 3 }, { track_number: 4 }];
    engine.videoTrack = { codec_string: 'avc1.640028' };
    engine.audioTracks = [{ track_number: 1, codec_string: 'mp4a.40.2' },
        { track_number: 2, codec_string: 'mp4a.40.2' }];
    engine._sourceBufferMime = 'video/mp4; codecs="avc1.640028, mp4a.40.2"';
    engine.audioTrack = engine.audioTracks[0];
    engine.video = { currentTime: 5, paused: false,
        pause() { this.paused = true; }, async play() { this.paused = false; },
        removeAttribute() {}, load() {}, addEventListener() {},
    };
    engine.mediaSource = new MediaSource();
    engine._queueBufferOperation = async action => action({ buffered: { length: 0 }, appendBuffer() {} });
    engine._createDemuxer = () => ({ destroy() {}, setTranscodeMode() {}, init: () => new Uint8Array([1]) });
    engine.demuxer = engine._createDemuxer();
    engine._configureAudioPipeline = async () => {};
    engine._bootAudioEncoder = async () => {};
    engine.segmentPayloadStart = 100;
    engine.firstClusterOffset = 110;
    engine.cueMap = [{ time: 0, offset: 10 }];
    const reloadSubtitles = () => {
        pending.push(...tracks.map((_, i) => ({ track_id: i + 3, start_ms: 1000,
            duration_ms: 10000, text: `Subtitle ${i}` })));
        engine._pullSubtitles();
    };
    engine._streamLoop = reloadSubtitles;
    reloadSubtitles();
    return { engine, tracks, reloadSubtitles };
}

for (const hasSeekTable of [true, false]) {
    test(`audio switches replace old cues after the previous stream stops (seek table: ${hasSeekTable})`, async () => {
        const { engine, tracks } = await harness();
        if (!hasSeekTable) engine.cueMap = [];
        for (const audio of [2, 1, 2]) {
            let finishStream;
            engine._streamPromise = new Promise(resolve => { finishStream = resolve; });
            const switching = engine.switchAudioTrack(audio);
            // Model a final subtitle arriving while the old stream shuts down.
            tracks[0].addCue({ text: 'Late cue from old stream' });
            finishStream();
            await switching;
            engine._streamPromise = null;
            assert.equal(engine._streamError, null);
            assert.equal(engine.audioTrack.track_number, audio);
            assert.equal(engine.video.currentTime, 5);
            assert.equal(engine.video.paused, false);
            tracks.forEach((track, i) => {
                assert.equal(engine.textTracks[i + 3].htmlTrack, track);
                assert.equal(track.mode, i === 0 ? 'showing' : 'hidden');
                assert.equal(track.cues.length, 1);
                assert.equal(track.cues[0].text, `Subtitle ${i}`);
            });
        }
    });
}

test('automatic AAC retry also replaces subtitle cues without changing their selection', async () => {
    const { engine, tracks, reloadSubtitles } = await harness();
    await engine._retryAudioAsAac(new Error('audio decoder failed'));
    assert(tracks.every(track => track.cues.length === 0));
    reloadSubtitles();
    assert(tracks.every(track => track.cues.length === 1));
    assert.equal(tracks[0].mode, 'showing');
    assert.equal(tracks[1].mode, 'hidden');
});
