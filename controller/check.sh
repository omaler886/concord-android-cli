#!/usr/bin/env bash
set -euo pipefail

# Run in the product checkout, before the NDK action changes the C++ runtime.
if [[ $# != 1 || ( $1 != android-cli && $1 != smart ) ]]; then
    echo "Usage: bash ../controller/check.sh {android-cli|smart}" >&2
    exit 2
fi
notice=android-cli/SMART-NOTICES.txt
if [[ $1 == smart ]]; then
    [[ -s $notice ]] || { echo "Missing Smart notice" >&2; exit 1; }
elif [[ -e $notice ]]; then
    echo "Wrong source tree: standard build would be labelled Smart" >&2
    exit 1
fi

export CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
export RUSTUP_TOOLCHAIN
RUSTUP_TOOLCHAIN=$(python3 -c 'import tomllib; print(tomllib.load(open("rust-toolchain.toml", "rb"))["toolchain"]["channel"])')

# One feature graph per invocation. loopback uses fake devices, not /dev/net/tun.
cargo test --locked -p concord-desktop -p concord-config -p concord-tun \
    --test managed --test tiers --test loopback

packages=(-p concord-tun)
filters=(runner::tests::)
required=(android_style_platforms_install_no_routes)
if [[ $1 == smart ]]; then
    packages+=(-p concord-group)
    filters+=(smart::learning:: smart::store:: smart::model::)
    required+=(udp_silence_only_moves_the_affected_endpoint same_config_shares_only_while_live_and_bad_snapshots_are_recoverable)
fi
# libtest exits successfully on zero matches; require the critical cases to run.
log=$(mktemp)
trap 'rm -f -- "$log"' EXIT
cargo test --locked "${packages[@]}" --lib -- --format pretty --color never "${filters[@]}" | tee "$log"
for name in "${required[@]}"; do
    grep -Fq "::${name} ... ok" "$log" || { echo "Missing test: $name" >&2; exit 1; }
done

# The managed integration test checks rejection. Exercise a successful launch too,
# using its host executable and a temporary, loopback-only profile.
python3 - "${CARGO_TARGET_DIR:-target}/debug/concord" <<'PY'
import json
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

binary = Path(sys.argv[1]).resolve(strict=True)
with tempfile.TemporaryDirectory() as directory:
    home = Path(directory)
    original = home / "config.yaml"
    original.write_text("untouched")
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        addr = reserve.getsockname()
    profile = home / "profile.yaml"
    data = (f"mixed-port: {addr[1]}\nbind-address: 127.0.0.1\nallow-lan: false\n"
            "tun: {enable: false}\nrules: ['MATCH,DIRECT']\n")
    profile.write_text(data)
    args = ["-f", profile.name, "-d", "."]
    result = subprocess.check_output([binary, "-t", *args], cwd=home, timeout=15)
    if not isinstance(json.loads(result)["warnings"], list):
        raise SystemExit("Invalid managed preflight response")
    with subprocess.Popen([binary, *args], cwd=home) as proc:
        try:
            deadline = time.monotonic() + 15
            while True:
                if proc.poll() is not None or time.monotonic() >= deadline:
                    raise SystemExit("Managed listener did not start")
                try:
                    client = socket.create_connection(addr, timeout=3)
                    break
                except ConnectionRefusedError:
                    time.sleep(0.1)
            with client:
                client.sendall(b"\x05\x01\x00")
                with client.makefile("rb") as reply:
                    if reply.read(2) != b"\x05\x00":
                        raise SystemExit("Managed SOCKS5 negotiation failed")
            if not (home / "concord-state" / "config.yaml").is_file():
                raise SystemExit("Missing isolated working copy")
            proc.terminate()
            if proc.wait(timeout=15) != 0:
                raise SystemExit("Managed shutdown failed")
        finally:
            if proc.poll() is None:
                proc.kill()
    if original.read_text() != "untouched" or profile.read_text() != data:
        raise SystemExit("Managed mode changed a caller-owned file")
print("Managed launch, loopback handshake, SIGTERM and profile isolation passed")
PY
