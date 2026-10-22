# In-Browser MKV Player (Serverless WASM Transcoder)

A blazing-fast, serverless, Just-In-Time (JIT) video transcoder that runs entirely in the browser. 

This engine takes standard Matroska (`.mkv`) video streams, demuxes them using a custom Rust/C WebAssembly pipeline, transcodes unsupported audio on the fly using the browser's hardware-accelerated WebCodecs API, and feeds standard Fragmented MP4 (`fMP4`) chunks directly into an HTML5 `<video>` tag via MediaSource Extensions (MSE).

Absolutely no backend server required. It works completely offline.

## Key Features

* **Zero-Copy Memory Architecture:** Passes memory pointers directly from C/Rust into JavaScript `Float32Arrays`, completely eliminating expensive RAM duplication during the transcoding loop.
* **Serverless & Offline-Ready:** Because the engine runs entirely on the client's CPU/GPU, it can be deployed as a static site or PWA. Drop a local 2GB MKV file into it on an airplane, and it will play natively.
* **Dynamic Audio Polymorphism:** * Automatically detects hardware capabilities. 
  * Triggers the WebAssembly transcoder (to AAC) only when necessary.
  * **Apple Safari Cheat Code:** Natively passes through Dolby Digital (AC3) and Dolby Digital Plus (EAC3) on iOS and macOS, bypassing the transcoder entirely for 0% CPU overhead.
* **Hardware-Accelerated Encoding:** Bypasses heavy software encoders by piping raw PCM audio into the browser's native `AudioEncoder` for rapid AAC compression.

## Architecture Pipeline

1. **Network/Disk:** Fetches binary chunks of an MKV file via Fetch API or local File interface.
2. **WASM Demuxer:** Rust parses the EBML Matroska clusters and extracts the compressed video/audio frames.
3. **Hardware Routing:**
   * *If Direct Play Supported:* Rust packages the raw frames into MP4 `moof`/`mdat` boxes.
   * *If Transcode Required:* FFmpeg (C) decodes the audio to raw PCM -> JS WebCodecs encodes to AAC -> Rust packages into MP4 boxes.
4. **Playback:** JS pushes the final MP4 byte-stream into the `SourceBuffer` for seamless playback.

## Future Roadmap

* [ ] **Standard MP4 Multiplexing:** Rewrite the remuxer to build a master `moov` atom at the end of the file, allowing users to download the full, transcoded `.mp4` for offline hardware players (iPods, TVs).
* [ ] **Dynamic Audio Resampling:** Compile `libswresample` into the WASM pipeline to support downsampling rare 96kHz/88.2kHz tracks to the standard 48kHz for the WebCodecs API.
* [x] **Buffer Management:** Count buffered media beyond gaps, evict played data at appended video keyframes, and reduce read-ahead under quota pressure. Keep the pending fragment and retry when playback frees space. Queue eviction with appends and cancel pending quota waits on seek or destruction.

## Playback Regression Checks

Run `node --test scripts/test-playback.mjs` with Node.js. These checks use simulated media events to cover discontinuous buffering, serialized/keyframe-aware eviction, quota recovery, and cancellation during seeking or destruction, without automatic seeks. Verify playback on the affected browser/device as well; these checks do not exercise a browser decoder.

Video decode timestamps must remain continuous within each MP4 `trun`. Matroska timestamps are presentation times and may jump ahead in decode order with deep HEVC B-frame reordering. Treating that as a decode-clock discontinuity corrupts the MP4 composition offsets and can stall playback even with plenty of buffered data. The Rust regression test reconstructs timestamps from emitted MP4 bytes across fragment boundaries and after a reset.

To run the Rust suite with the installed Emscripten/FFmpeg toolchain, activate Emscripten, set `MKV_ENGINE_TEST=1` in the environment, then run from `streaming-engine`:

```text
cargo test --offline --release --target wasm32-unknown-emscripten --no-run
```

Pass the generated `target/wasm32-unknown-emscripten/release/deps/streaming_engine-<hash>.js` path to `node ../scripts/test-engine.mjs`. The test entry point must be exported; loading a modularized Emscripten test module without `_main` does not run its tests.

Unset `MKV_ENGINE_TEST` before rebuilding the production module with `cargo build --offline --release --target wasm32-unknown-emscripten`. Deploy `mkv_lib.js` together with the rebuilt `streaming-engine.js` and `streaming_engine.wasm` from `streaming-engine/target/wasm32-unknown-emscripten/release/` (the runtime import path). The checked-in `pkg` directory and older source-distribution archives are separate artifacts.

## Build Instructions

To build this project from source, you will need Rust, `wasm-pack`, and Emscripten installed.

**Note on FFmpeg:** This repository does *not* include the FFmpeg C-source code. To compile the decoder, you must download the FFmpeg source, compile it to WebAssembly using Emscripten, and place the resulting static libraries (`.a`) and headers in the `c_src/ffmpeg_src/` directory before running `cargo build`.

For DTS audio, enable FFmpeg's `dca` decoder (`--enable-decoder=dca`) and parser (`--enable-parser=dca`). The decoder is not named `dts`; that configure option leaves DTS decoding disabled. Rust recognizes Matroska `A_DTS` tracks and routes them through FFmpeg to PCM, then the browser's existing AAC encoder. Rebuild FFmpeg and the Rust WASM engine together after changing the decoder configuration.

## License & Acknowledgements

This project's custom Rust and JavaScript codebase is open-source. 

**FFmpeg Disclaimer:**
This software uses libraries from the [FFmpeg](http://ffmpeg.org) project under the **LGPLv2.1** license. FFmpeg is a trademark of Fabrice Bellard, originator of the FFmpeg project. The pre-compiled WebAssembly binaries in this project dynamically link to FFmpeg's decoders.
