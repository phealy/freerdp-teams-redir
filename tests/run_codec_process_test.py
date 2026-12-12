"""Compile the native codec regression against the matching libwebrtc prebuilt."""
import os
from pathlib import Path
import shlex
import subprocess
import sys

module, fixtures, output = map(Path, sys.argv[1:4])
repository = Path(__file__).resolve().parents[1]
sanitize = "--sanitize" in sys.argv
worker_command = [
    "clang", "-std=c11", "-O1", "-g", "-Wall", "-Wextra", "-Werror",
    str(repository / "shim/codec_worker.c"),
] + shlex.split(subprocess.check_output(
    ["pkg-config", "--cflags", "--libs", "libavcodec", "libavutil"], text=True))
if sanitize:
    worker_command += ["-fsanitize=address,undefined"]
worker_command += ["-o", str(output.parent / "teams-redir-codec")]
subprocess.run(worker_command, check=True)
library = next((module / "build/cargo/release/build").glob(
    "scratch-*/out/livekit_webrtc/livekit/*/*/lib/libwebrtc.a"))
root = library.parent.parent
include = root / "include"
definitions = next(shlex.split(line.partition("=")[2])
                   for line in (root / "webrtc.ninja").read_text().splitlines()
                   if line.startswith("defines = "))
command = [
    "clang++", "-std=c++20", "-O1", "-g", "-fno-rtti",
    "-nostdinc++", "-nostdlib++", "-Wno-nullability-completeness",
] + definitions + ["-UNDEBUG", "-DUSE_CODEC_WORKER"]
if sanitize:
    command += ["-fsanitize=address,undefined", "-fno-sanitize=vptr"]
for path in (include / "third_party/libc++/src/include",
             include / "third_party/libc++abi/src/include"):
    command += ["-isystem", str(path)]
for path in (include, include / "third_party/abseil-cpp",
             include / "third_party/libyuv/include",
             include / "buildtools/third_party/libc++",
             repository / "vendor/webrtc-sys/include",
             repository / "vendor/webrtc-sys/src"):
    command += ["-I", str(path)]
command += [
    str(repository / "tests/test_codec_process.cpp"),
    str(repository / "vendor/webrtc-sys/src/video_decoder_factory.cpp"),
    str(repository / "vendor/webrtc-sys/src/codec_process.cpp"),
    str(library), "-ldl", "-lpthread", "-lm", "-o", str(output)]
subprocess.run(command, check=True)
environment = os.environ.copy()
# Deliberate SIGSEGV tests must use the child's normal fatal-signal disposition.
environment["ASAN_OPTIONS"] = f"detect_leaks=1:handle_segv=0:log_path={output.parent / 'codec-asan'}"
environment["UBSAN_OPTIONS"] = "halt_on_error=1"
subprocess.run([str(output), str(fixtures), "hardware"],
               env=environment, check=True)
environment["LIBVA_DRIVER_NAME"] = "teams-redir-unavailable-test"
subprocess.run([str(output), str(fixtures), "software"],
               env=environment, check=True)
helper = output.parent / "teams-redir-codec"
retained = output.parent / "teams-redir-codec-real"
helper.rename(retained)
try:
    environment.pop("LIBVA_DRIVER_NAME", None)
    subprocess.run([str(output), str(fixtures), "software"],
                   env=environment, check=True)
    subprocess.run(["clang", "-std=c11", "-Wall", "-Wextra", "-Werror",
                    str(repository / "tests/codec_worker_faults.c"),
                    "-o", str(helper)], check=True)
    subprocess.run([str(output), str(fixtures), "protocol"],
                   env=environment, check=True)
finally:
    helper.unlink(missing_ok=True)
    retained.rename(helper)
assert not list(output.parent.glob("codec-asan.*")), "Sanitizer report generated"
