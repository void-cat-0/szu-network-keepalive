#!/usr/bin/env bash
# 把引擎与界面两个二进制追加到安装器末尾，产出单文件安装包。
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
target=${1:-x86_64-pc-windows-gnu}
target_dir=${CARGO_TARGET_DIR:-$root/target}
out="$target_dir/$target/release"

python3 - "$out" "$root" <<'PY'
import pathlib
import struct
import sys

out = pathlib.Path(sys.argv[1])
root = pathlib.Path(sys.argv[2])
setup = out / "szu-net-setup.exe"
engine = out / "szu-net-engine.exe"
ui = out / "szu-net-ui.exe"
for path in (setup, engine, ui):
    if not path.is_file():
        raise SystemExit(f"缺少 {path}，先 cargo build --release --bins")

blob = setup.read_bytes() + engine.read_bytes() + ui.read_bytes()
footer = b"SZUNPKG1" + struct.pack("<QQ", engine.stat().st_size, ui.stat().st_size)
destination = root / "dist" / "SZU-Setup.exe"
destination.parent.mkdir(exist_ok=True)
destination.write_bytes(blob + footer)
print(f"安装包：{destination}（{destination.stat().st_size / 1024 / 1024:.1f} MB）")
PY
