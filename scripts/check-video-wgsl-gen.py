#!/usr/bin/env python3
"""Verify crates/rune-media-surface/src/native_surface/wgsl_gen.rs.inc matches video.wgsl.

Checks the BLAKE3-256 sentinel (`b3:<64-hex>`) using either `b3sum` on PATH or
the Python `blake3` package. Exits 0 if matched, 1 on drift or parse error, and
2 if neither `b3sum` nor `blake3` is available when `--require` is passed.
"""

from __future__ import annotations

import pathlib
import re
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
VIDEO_WGSL = ROOT / "crates/rune-media-surface/src/native_surface/video.wgsl"
WGSL_GEN = ROOT / "crates/rune-media-surface/src/native_surface/wgsl_gen.rs.inc"
SENTINEL_RE = re.compile(r'const\s+WGSL\s*:\s*&str\s*=\s*"(b3:[0-9a-f]{64})";')


def compute_blake3(path: pathlib.Path) -> str | None:
    try:
        import blake3  # type: ignore[import-not-found]

        return "b3:" + blake3.blake3(path.read_bytes()).hexdigest()
    except ModuleNotFoundError:
        pass

    b3sum = shutil.which("b3sum")
    if b3sum is not None:
        proc = subprocess.run(
            [b3sum, "--no-names", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"b3sum failed: {proc.stderr.strip()}")
        return "b3:" + proc.stdout.strip()
    return None


def main() -> int:
    require = "--require" in sys.argv[1:]
    inc_text = WGSL_GEN.read_text(encoding="utf-8")
    match = SENTINEL_RE.search(inc_text)
    if match is None:
        print(f"check-video-wgsl-gen: FAIL: no b3 sentinel found in {WGSL_GEN}", file=sys.stderr)
        return 1
    expected = match.group(1)
    try:
        actual = compute_blake3(VIDEO_WGSL)
    except RuntimeError as exc:
        print(f"check-video-wgsl-gen: FAIL: {exc}", file=sys.stderr)
        return 1
    if actual is None:
        msg = "neither Python `blake3` nor `b3sum` is installed"
        if require:
            print(f"check-video-wgsl-gen: FAIL: {msg}", file=sys.stderr)
            return 2
        print(f"check-video-wgsl-gen: SKIP ({msg})")
        return 0
    if actual != expected:
        print(
            f"check-video-wgsl-gen: DRIFT in {WGSL_GEN.relative_to(ROOT)}\n"
            f"  expected: {expected}\n"
            f"  actual:   {actual}",
            file=sys.stderr,
        )
        return 1
    print(f"check-video-wgsl-gen: OK ({actual})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
