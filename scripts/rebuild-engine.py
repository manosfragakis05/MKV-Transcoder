#!/usr/bin/env python3
"""Rebuild the source archive without downloading Cargo dependencies."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys


TARGET = "wasm32-unknown-emscripten"
FFMPEG_ARGS = [
    "--prefix=../ffmpeg-wasm-lib", "--target-os=none", "--arch=wasm32",
    "--enable-cross-compile", "--cc=emcc", "--cxx=em++", "--ar=emar",
    "--ranlib=emranlib", "--disable-programs", "--disable-doc",
    "--disable-debug", "--disable-network", "--disable-autodetect",
    "--disable-asm", "--disable-everything", "--enable-swresample",
    # FFmpeg names its DTS decoder "dca" ("dts" silently leaves it disabled).
    "--enable-decoder=ac3,eac3,truehd,dca,flac,opus,vorbis,aac,mp3,alac",
    "--enable-parser=ac3,dca,flac,opus,vorbis,aac,mpegaudio",
    "--extra-cflags=-O3 -msimd128 -flto",
    "--extra-cxxflags=-O3 -msimd128 -flto",
    "--extra-ldflags=-O3 -msimd128 -flto",
]


def run(command, cwd, env):
    print("Running:", subprocess.list2cmdline([str(arg) for arg in command]), flush=True)
    subprocess.run(command, cwd=cwd, env=env, check=True)


def executable(name, explicit=None, candidates=()):
    found = explicit or shutil.which(name)
    if not found:
        found = next((str(path) for path in candidates if Path(path).is_file()), None)
    if not found:
        raise SystemExit(f"Required tool missing: {name}. See REBUILD_README.txt.")
    return str(Path(found).resolve())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--emsdk", help="Installed/activated Emscripten SDK directory")
    parser.add_argument("--shell", help="POSIX sh executable (MSYS2 sh on Windows)")
    parser.add_argument("--make", help="GNU make executable")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--skip-ffmpeg", action="store_true", help="Use already rebuilt FFmpeg archives")
    parser.add_argument("--allow-toolchain-change", action="store_true")
    parser.add_argument("--verify-only", action="store_true", help="Check the packaged source manifest")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent
    if not (root / "engine/Cargo.toml").is_file():
        raise SystemExit("Run the rebuild.py from the extracted rebuild archive.")
    manifest = json.loads((root / "SOURCE_MANIFEST.json").read_text(encoding="utf-8"))
    if args.verify_only:
        for relative, expected in manifest["files"].items():
            actual = hashlib.sha256((root / relative).read_bytes()).hexdigest()
            if actual != expected:
                raise SystemExit(f"Source manifest mismatch: {relative}")
        print(f"Verified {len(manifest['files'])} packaged source files.")
        return
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    sdk_value = args.emsdk or os.environ.get("EMSDK")
    if not sdk_value:
        emcc = shutil.which("emcc") or shutil.which("emcc.bat")
        if emcc:
            sdk_value = str(Path(emcc).resolve().parents[2])
    if not sdk_value:
        parser.error("Activate emsdk or supply --emsdk /path/to/emsdk")
    sdk = Path(sdk_value).resolve()
    emscripten = sdk / "upstream/emscripten"
    version = (emscripten / "emscripten-version.txt").read_text().strip().strip('"')
    rustc = executable("rustc")
    rust_version = subprocess.check_output([rustc, "--version"], text=True).strip()
    if not args.allow_toolchain_change:
        if version != "4.0.10" or not rust_version.startswith("rustc 1.94.0 "):
            raise SystemExit("Expected Emscripten 4.0.10 and Rust 1.94.0; use --allow-toolchain-change for an intentional upgrade.")
    shell = executable("sh", args.shell, ["C:/msys64/usr/bin/sh.exe", "C:/Program Files/Git/bin/sh.exe"])
    make = executable("make", args.make, ["C:/msys64/usr/bin/make.exe"])
    cargo = executable("cargo")
    work = root / ".build"
    work.mkdir(exist_ok=True)
    env = os.environ.copy()
    env["EMSDK"] = str(sdk)
    env["EM_CONFIG"] = str(sdk / ".emscripten")
    env["EMSDK_PYTHON"] = sys.executable.replace("\\", "/")
    env["PYTHON"] = sys.executable.replace("\\", "/")
    env["EM_CACHE"] = str(work / "emscripten-cache")
    env["CARGO_HOME"] = str(work / "cargo-home")
    env["CARGO_TARGET_DIR"] = str(work / "cargo-target")
    env["CARGO_NET_OFFLINE"] = "true"
    env["SHELL"] = shell.replace("\\", "/")
    additions = [str(emscripten), str(sdk / "upstream/bin"), str(Path(shell).parent), str(Path(make).parent)]
    node_bins = sorted((sdk / "node").glob("*/bin"))
    if node_bins:
        additions.append(str(node_bins[-1]))
    env["PATH"] = os.pathsep.join(additions + [env.get("PATH", "")])
    engine = root / "engine"
    ffmpeg = engine / "c_src/ffmpeg_src"
    if not args.skip_ffmpeg:
        run([sys.executable, str(emscripten / "emconfigure.py"), shell, "./configure", *FFMPEG_ARGS], ffmpeg, env)
        # Both the shell and compiler wrappers must see the same explicit Python.
        run([sys.executable, str(emscripten / "emmake.py"), make, f"-j{args.jobs}",
             "libavcodec/libavcodec.a", "libswresample/libswresample.a", "libavutil/libavutil.a"], ffmpeg, env)
    for relative in ("libavcodec/libavcodec.a", "libswresample/libswresample.a", "libavutil/libavutil.a"):
        if not (ffmpeg / relative).is_file():
            raise SystemExit(f"Missing rebuilt FFmpeg archive: {relative}")
    # Always start a clean engine build for the source distribution, including
    # when a recipient has replaced FFmpeg with modified libraries.
    run([cargo, "clean", "--package", "streaming-engine", "--target", TARGET], engine, env)
    run([cargo, "build", "--frozen", "--release", "--target", TARGET], engine, env)
    built = work / "cargo-target" / TARGET / "release"
    dist = root / "dist"
    dist.mkdir(exist_ok=True)
    hashes = {}
    for name in ("streaming-engine.js", "streaming_engine.wasm"):
        shutil.copy2(built / name, dist / name)
        hashes[name] = hashlib.sha256((dist / name).read_bytes()).hexdigest()
    shutil.copy2(root / "runtime/mkv_lib.js", dist / "mkv_lib.js")
    # The browser wrapper's import targets the repository layout.
    # Keep its original copy in runtime/; offer a relocated copy for dist/.
    wrapper = (dist / "mkv_lib.js").read_text(encoding="utf-8-sig")
    imports = ("./runtime/streaming-engine.js",
               "./streaming-engine/target/wasm32-unknown-emscripten/release/streaming-engine.js")
    old = next((path for path in imports if path in wrapper), None)
    if old is None:
        raise SystemExit("Unexpected wrapper import; update the distribution relocation step.")
    (dist / "mkv_lib.js").write_text(wrapper.replace(old, "./streaming-engine.js", 1), encoding="utf-8", newline="\n")
    shutil.copy2(root / "THIRD_PARTY_NOTICES.txt", dist / "THIRD_PARTY_NOTICES.txt")
    (dist / "package.json").write_text('{"type":"module"}\n', encoding="utf-8")
    hashes["mkv_lib.js"] = hashlib.sha256((dist / "mkv_lib.js").read_bytes()).hexdigest()
    result = {"rustc": rust_version, "emscripten": version, "sha256": hashes}
    (dist / "BUILD_RESULT.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print("Build complete:", dist, flush=True)


if __name__ == "__main__":
    main()
