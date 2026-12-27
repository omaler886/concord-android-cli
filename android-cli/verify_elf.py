"""Fail the build if this is a library, a Linux/glibc binary or needs sidecar libraries."""
import os
import re
import subprocess
import sys
from pathlib import Path


def check(binary):
    def readelf(*args):
        return subprocess.check_output(["readelf", "-W", *args, str(binary)], text=True, env={**os.environ, "LC_ALL": "C"})

    def require(condition, reason):
        if not condition:
            raise SystemExit(reason)

    hdr = readelf("-h")
    prog = readelf("-l")
    dyn = readelf("-d")
    require("ELF64" in hdr and "AArch64" in hdr, "not AArch64 ELF64")
    require(re.search(r"Type:\s+DYN\b", hdr) and "PIE" in dyn, "not an executable PIE")
    require("[Requesting program interpreter: /system/bin/linker64]" in prog, "not Android linker64")
    segments = [s.split() for s in prog.splitlines() if s.strip().startswith("LOAD ")]
    require(segments, "no loadable segments")
    for s in segments:
        require(int(s[-1], 0) >= 16384 and (int(s[1], 0) - int(s[2], 0)) % 16384 == 0,
                "LOAD segment not 16 KiB compatible")
    libs = set(re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", dyn))
    platform = {"libc.so", "libdl.so", "libm.so", "liblog.so", "libandroid.so", "libz.so"}
    require("libc.so" in libs and libs <= platform, f"unexpected link dependencies: {sorted(libs)}")
    require("TEXTREL" not in dyn, "text relocation")
    print("Android ARM64 PIE | 16 KiB compatible |", ", ".join(sorted(libs)))


if __name__ == "__main__":
    check(Path(sys.argv[1]))
