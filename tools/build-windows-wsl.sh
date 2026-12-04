#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
target=x86_64-pc-windows-gnu

fxc=${GPUI_FXC_PATH:-}
if [[ -z "$fxc" ]]; then
    sdk_bin='/mnt/c/Program Files (x86)/Windows Kits/10/bin'
    fxc=$(find "$sdk_bin" -type f -path '*/x64/fxc.exe' -print 2>/dev/null | sort -V | tail -n 1)
fi
if [[ -z "$fxc" || ! -f "$fxc" ]]; then
    echo 'Could not find Windows SDK fxc.exe. Set GPUI_FXC_PATH to its WSL path.' >&2
    exit 1
fi

hlsl=$(find "$HOME/.cargo/registry/src" -path '*/gpui-pre-windows-*/src/shaders.hlsl' -print -quit)
if [[ -z "$hlsl" ]]; then
    echo 'GPUI Windows shader source is not in the Cargo cache; run cargo fetch first.' >&2
    exit 1
fi

log=$(mktemp)
if ! cargo build --release --target "$target" >"$log" 2>&1; then
    if ! grep -q 'shaders_bytes.rs' "$log"; then
        cat "$log" >&2
        rm -f "$log"
        exit 1
    fi
    echo 'GPUI Kit needs embedded DirectX shader bytecode for a release build; compiling it with Windows SDK FXC.'
fi
rm -f "$log"

out_root="$root/target/$target/release/build/gpui-pre-windows"
temp=$(mktemp -d /mnt/c/Windows/Temp/szu-gpui-shaders.XXXXXX)
trap 'rm -rf "$temp"' EXIT

python3 - "$fxc" "$hlsl" "$temp" "$out_root" <<'PY'
from pathlib import Path
import subprocess
import sys

fxc, hlsl, temp, out_root = map(Path, sys.argv[1:])

def windows_path(path):
    return subprocess.check_output(["wslpath", "-w", str(path)], text=True).strip()

modules = ["quad", "opaque_quad", "shadow", "path_tile", "underline",
           "monochrome_sprite", "subpixel_sprite", "polychrome_sprite"]
constants = []
for module in modules:
    for stage, profile, suffix in [("vertex", "vs_4_1", "VERTEX"),
                                   ("fragment", "ps_4_1", "FRAGMENT")]:
        name = f"{module.upper()}_{suffix}_BYTES"
        header = temp / f"{module}_{suffix.lower()}.h"
        subprocess.run([
            str(fxc), "/nologo", "/T", profile, "/E", f"{module}_{stage}",
            "/Fh", windows_path(header), "/Vn", name, "/O3", windows_path(hlsl),
        ], check=True)
        content = header.read_text(encoding="utf-8")
        declaration = content[content.find("const BYTE"):]
        definition = declaration[declaration.find("=") + 1:].strip()
        constants.append(
            f"const {name}: &[u8] = &{definition.replace('{', '[').replace('}', ']')}\n"
        )

out_dirs = list(out_root.glob("*/out"))
if not out_dirs:
    raise SystemExit(f"Cargo did not create a GPUI Windows OUT_DIR under {out_root}")
source = "".join(constants)
for out_dir in out_dirs:
    (out_dir / "shaders_bytes.rs").write_text(source, encoding="utf-8")
print(f"Generated GPUI's {len(constants)} release shaders in {len(out_dirs)} Cargo OUT_DIRs.")
PY

cargo build --release --target "$target" "$@"
echo "Built $root/target/$target/release/szu-network-keepalive.exe"
