#!/usr/bin/env python3
"""Measure PDF page delivery to an emulated Kitty terminal on Unix.

The reader drains protocol bytes and can decode uploads, but does not display images.
Run binaries sequentially without competing build workloads. Results are
JSON, including individual timings and medians after navigation warm-up.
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
    parser.add_argument("pdf", help="PDF with at least samples + 3 pages")
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--pdfium-lib", help="Directory containing a compatible Pdfium library")
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("--navigation-only", action="store_true", help="Skip pan and zoom samples")
    parser.add_argument("--scroll-steps", type=int, default=3, help="Vertical arrow steps; stay within the page's scroll bounds")
    parser.add_argument("--scroll-zoom", type=int, choices=range(2, 10), help="Zoom preset before measuring scroll steps")
    parser.add_argument("--kitty-compression", action="store_true", help="Emulate support for compressed Kitty transmissions")
    parser.add_argument("--decode-images", action="store_true", help="Include Base64 decoding, decompression, and pixel checksums in frame timings")
    args = parser.parse_args()
    if args.samples < 1 or args.timeout <= 0 or args.scroll_steps < 0:
        parser.error("samples and timeout must be positive; scroll-steps cannot be negative")

    master, slave = pty.openpty()
    # A fixed 100-column content area with 10 by 20 pixel cells.
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 41, 100, 1000, 820))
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
            [args.binary, "--theme", "idea-dark", "--color", "truecolor", args.pdf],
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

        def read_frame():
            nonlocal capabilities_sent
            received = 0
            frame_data = bytearray() if args.decode_images else None
            synchronized = False
            compression_probed = False
            placed = False
            deadline = time.monotonic() + args.timeout
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    errors.seek(0)
                    raise RuntimeError(errors.read().decode(errors="replace"))
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                chunk = os.read(master, 262144)
                received += len(chunk)
                if frame_data is not None:
                    frame_data.extend(chunk)
                buffer.extend(chunk)
                compression_probed = compression_probed or b"i=32" in buffer
                while b"\x1b[6n" in buffer:
                    os.write(master, b"\x1b[1;1R")
                    buffer[:] = buffer.replace(b"\x1b[6n", b"", 1)
                if not capabilities_sent and b"\x1b[5n" in buffer:
                    compression = b"\x1b_Gi=32;OK\x1b\\" if args.kitty_compression and compression_probed else b""
                    os.write(master, b"\x1b_Gi=31;OK\x1b\\" + compression + b"\x1b[?1;2;4c\x1b[6;20;10t\x1b[0n")
                    capabilities_sent = True
                synchronized = synchronized or b"\x1b[?2026h" in buffer
                placed = placed or b"a=p,U=1" in buffer
                if placed and (not synchronized or b"\x1b[?2026l" in buffer):
                    while select.select([master], [], [], 0.01)[0]:
                        chunk = os.read(master, 262144)
                        received += len(chunk)
                        if frame_data is not None:
                            frame_data.extend(chunk)
                    if frame_data is not None:
                        decode_frame(frame_data)
                    buffer.clear()
                    return received
                # Rescanning a complete image payload would distort write timings.
                del buffer[:-64]
            raise TimeoutError("No Kitty image frame; check Pdfium and the PDF page count")

        def step(key):
            started = time.monotonic()
            os.write(master, key)
            size = read_frame()
            return round((time.monotonic() - started) * 1000, 2), size

        try:
            started = time.monotonic()
            read_frame()
            startup = round((time.monotonic() - started) * 1000, 2)
            for key in (b"n", b"p", b"n"):
                step(key)
            new, revisits, sizes = [], [], []
            for _ in range(args.samples):
                elapsed, size = step(b"n")
                new.append(elapsed)
                sizes.append(size)
                for key in (b"p", b"n"):
                    revisits.append(step(key)[0])
            scroll_setup = None
            if not args.navigation_only and args.scroll_zoom is not None:
                scroll_setup = step(str(args.scroll_zoom).encode())[0]
                scroll_setup += step(b"g")[0]
            pan_samples = [] if args.navigation_only else [step(b"\x1b[B") for _ in range(args.scroll_steps)]
            pan = [sample[0] for sample in pan_samples]
            zoom = [] if args.navigation_only else [step(key)[0] for key in (b"+", b"-", b"+", b"-")]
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
                "pdf": args.pdf,
                "kitty_compression": args.kitty_compression,
                "decoded_images": decoded_images,
                "startup_ms": startup,
                "peak_rss_kib": peak_rss_kib,
                "new_page_ms": new,
                "revisit_ms": revisits,
                "new_median_ms": statistics.median(new),
                "revisit_median_ms": statistics.median(revisits),
                "frame_bytes": sizes,
                "pan_ms": pan,
                "pan_bytes": [sample[1] for sample in pan_samples],
                "scroll_setup_ms": scroll_setup,
                "zoom_ms": zoom,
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
