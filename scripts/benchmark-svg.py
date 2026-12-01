#!/usr/bin/env python3
"""Measure SVG animation or static image delivery to an emulated Kitty terminal on Unix.

The reader drains protocol bytes and can decode uploads, but does not display images.
Run binaries sequentially without competing build workloads. Results are
JSON, including startup, frame delivery, and optional autoplay loop timings.
"""

import argparse
import base64
import hashlib
import re
import zlib
import fcntl
import json
import os
import pty
import select
import signal
import statistics
import struct
import subprocess
import tempfile
import termios
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", help="Debug peek executable")
    parser.add_argument("svg", help="Animated SVG fixture, or static image with --first-frame-only")
    parser.add_argument("--first-frame-only", action="store_true", help="Measure initial display without animation playback or navigation")
    parser.add_argument("--columns", type=int, default=100)
    parser.add_argument("--rows", type=int, default=40)
    parser.add_argument("--cell-width", type=int, default=10)
    parser.add_argument("--cell-height", type=int, default=20)
    parser.add_argument("--loop-frames", type=int, default=0, help="Frames per loop; measure two autoplay loops before stepping")
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--pdfium-lib", help="Directory containing a compatible Pdfium library")
    parser.add_argument("--timeout", type=float, default=120)

    parser.add_argument("--kitty-compression", action="store_true", help="Emulate support for compressed Kitty transmissions")
    parser.add_argument("--decode-images", action="store_true", help="Include Base64 decoding, decompression, and pixel checksums in frame timings")
    args = parser.parse_args()
    if args.samples < 1 or args.timeout <= 0 or min(args.columns, args.rows, args.cell_width, args.cell_height) <= 0 or args.loop_frames < 0:
        parser.error("samples, dimensions, and timeout must be positive; loop-frames cannot be negative")
    if args.first_frame_only and args.loop_frames:
        parser.error("first-frame-only cannot be combined with loop-frames")

    master, slave = pty.openpty()
    # Fix the content area and pixel metrics for repeatable comparisons.
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", args.rows + 1, args.columns, args.columns * args.cell_width, (args.rows + 1) * args.cell_height))
    env = os.environ.copy()
    for key in ("TMUX", "STY", "NO_COLOR", "WEZTERM_EXECUTABLE", "KONSOLE_VERSION"):
        env.pop(key, None)
    env.update(TERM="xterm-kitty", PEEK_PDF_PROFILE="1")
    if args.pdfium_lib:
        env["LD_LIBRARY_PATH"] = args.pdfium_lib + os.pathsep + env.get("LD_LIBRARY_PATH", "")

    def setup_terminal():
        signal.pthread_sigmask(signal.SIG_SETMASK, [])
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    with tempfile.TemporaryFile() as errors:
        proc = subprocess.Popen(
            [args.binary, "--theme", "idea-dark", "--color", "truecolor", args.svg],
            stdin=slave,
            stdout=slave,
            stderr=errors,
            env=env,
            start_new_session=True,
            preexec_fn=setup_terminal,
        )
        buffer = bytearray()
        capabilities_sent = False
        decoded_images = []

        def decode_frame(data):
            metadata = None
            payload = []
            for match in re.finditer(rb"\x1b_G([^;\x1b]*);([^\x1b]*)\x1b\\", data):
                header, chunk = match.groups()
                fields = dict(part.split(b"=", 1) for part in header.split(b",") if b"=" in part)
                if fields.get(b"a") == b"T":
                    metadata, payload = fields, [chunk]
                elif metadata is not None and b"m" in fields:
                    payload.append(chunk)
                else:
                    continue
                if fields.get(b"m") != b"0":
                    continue
                started = time.monotonic()
                pixels = base64.b64decode(b"".join(payload), validate=True)
                compressed = metadata.get(b"o") == b"z"
                if compressed:
                    pixels = zlib.decompress(pixels)
                width, height = int(metadata[b"s"]), int(metadata[b"v"])
                assert metadata[b"f"] == b"32" and len(pixels) == width * height * 4
                decoded_images.append({
                    "width": width, "height": height, "compressed": compressed,
                    "sha256": hashlib.sha256(pixels).hexdigest(),
                    "decode_ms": round((time.monotonic() - started) * 1000, 3),
                })
                metadata = None

        def read_frame(pause_ack=False):
            nonlocal capabilities_sent
            deadline = time.monotonic() + args.timeout
            # Narrow status bars can omit the pause icon. Allow enough quiet
            # time for an in-flight cold frame, using startup as the bound.
            quiet_interval = max(0.5, 2 * startup / 1000) if pause_ack else 0
            quiet_deadline = time.monotonic() + quiet_interval
            end_marker = b"\x1b[?2026l"
            while time.monotonic() < deadline:
                while end_marker in buffer:
                    end = buffer.index(end_marker) + len(end_marker)
                    frame = bytes(buffer[:end])
                    del buffer[:end]
                    if (pause_ack and "⏸".encode() in frame) or (not pause_ack and b"a=p,U=1" in frame):
                        if args.decode_images:
                            decode_frame(frame)
                        return len(frame)
                if proc.poll() is not None:
                    errors.seek(0)
                    raise RuntimeError(errors.read().decode(errors="replace"))
                if not select.select([master], [], [], 0.05)[0]:
                    if pause_ack and time.monotonic() >= quiet_deadline:
                        return 0
                    continue
                buffer.extend(os.read(master, 262144))
                quiet_deadline = time.monotonic() + quiet_interval
                while b"\x1b[6n" in buffer:
                    os.write(master, b"\x1b[1;1R")
                    buffer[:] = buffer.replace(b"\x1b[6n", b"", 1)
                if not capabilities_sent and b"\x1b[5n" in buffer:
                    compression = b"\x1b_Gi=32;OK\x1b\\" if args.kitty_compression and b"i=32" in buffer else b""
                    os.write(master, b"\x1b_Gi=31;OK\x1b\\" + compression + b"\x1b[?1;2;4c" + f"\x1b[6;{args.cell_height};{args.cell_width}t".encode() + b"\x1b[0n")
                    capabilities_sent = True
            raise TimeoutError("No Kitty image frame before timeout")

        def step(key):
            started = time.monotonic()
            os.write(master, key)
            size = read_frame()
            return round((time.monotonic() - started) * 1000, 2), size

        try:
            started = time.monotonic()
            read_frame()
            startup = round((time.monotonic() - started) * 1000, 2)
            playback_loops = []
            if args.loop_frames:
                for _ in range(2):
                    started = time.monotonic()
                    for _ in range(args.loop_frames):
                        read_frame()
                    playback_loops.append(round((time.monotonic() - started) * 1000, 2))
            new, revisits, sizes = [], [], []
            if not args.first_frame_only:
                os.write(master, b" ")
                read_frame(pause_ack=True)
                for key in (b"n", b"p", b"n"):
                    step(key)
                for _ in range(args.samples):
                    elapsed, size = step(b"n")
                    new.append(elapsed)
                    sizes.append(size)
                    for key in (b"p", b"n"):
                        revisits.append(step(key)[0])
            errors.seek(0)
            stages = {}
            for line in errors.read().decode(errors="replace").splitlines():
                fields = line.split()
                if len(fields) == 3 and fields[0] == "PEEK_PDF_TIMING":
                    stages.setdefault(fields[1], []).append(float(fields[2]))
            peak_rss_kib = None
            try:
                with open(f"/proc/{proc.pid}/status", encoding="utf-8") as status:
                    for line in status:
                        if line.startswith("VmHWM:"):
                            peak_rss_kib = int(line.split()[1])
                            break
            except OSError:
                pass
            print(json.dumps({
                "binary": args.binary,
                "svg": args.svg,
                "columns": args.columns, "rows": args.rows,
                "cell_pixels": [args.cell_width, args.cell_height],
                "playback_loops_ms": playback_loops,
                "kitty_compression": args.kitty_compression,
                "first_frame_only": args.first_frame_only,
                "decoded_images": decoded_images,
                "startup_ms": startup,
                "peak_rss_kib": peak_rss_kib,
                "forward_step_ms": new,
                "cached_step_ms": revisits,
                "new_median_ms": statistics.median(new) if new else None,
                "revisit_median_ms": statistics.median(revisits) if revisits else None,
                "frame_bytes": sizes,
                "stages_ms": stages,
                "stage_medians_ms": {key: statistics.median(values) for key, values in stages.items()},
            }), flush=True)
        finally:
            try:
                if proc.poll() is None:
                    os.write(master, b"q")
                    try:
                        proc.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
            finally:
                os.close(master)
                os.close(slave)


if __name__ == "__main__":
    main()
