#!/usr/bin/env bash
# 在标准 Linux 上交叉编译 Windows 三个二进制并打包成 dist/SZU-Setup.exe。
#
# 需要：
#   - cargo/rustc（已执行 rustup target add x86_64-pc-windows-gnu）
#   - mingw-w64：x86_64-w64-mingw32-gcc、x86_64-w64-mingw32-windres
#   - python3
# 不依赖 WSL、Windows SDK 或 fxc.exe：GPUI 的 Release 着色器字节码内置在
# tools/gpui-shaders/ 里，按 gpui-pre-windows 版本用源文件哈希核对。
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
target=x86_64-pc-windows-gnu
target_dir=${CARGO_TARGET_DIR:-$root/target}

# 界面进程里出现会泵消息的同步调用（ShellExecute/MessageBox/文件对话框）时，
# 会在 gpui 借用 App 期间重入事件循环并 panic。编译前先扫一遍。
"$root/tools/check-ui-thread.sh"

command -v python3 >/dev/null || {
    echo '缺少 python3。' >&2
    exit 1
}
libdir=$(rustc --print target-libdir --target "$target" 2>/dev/null || true)
if [[ -z "$libdir" ]] || ! compgen -G "$libdir/libstd-*.rlib" >/dev/null; then
    echo "缺少 Rust 目标 $target：先运行 rustup target add $target" >&2
    exit 1
fi
for tool in x86_64-w64-mingw32-gcc x86_64-w64-mingw32-windres; do
    if ! command -v "$tool" >/dev/null; then
        echo "缺少 $tool：安装 mingw-w64（Debian/Ubuntu: apt install mingw-w64；Arch: pacman -S mingw-w64-gcc）。" >&2
        exit 1
    fi
done

log=$(mktemp)
trap 'rm -f "$log"' EXIT
if ! cargo build --release --target "$target" --bins "$@" >"$log" 2>&1; then
    if ! grep -q 'shaders_bytes.rs' "$log"; then
        cat "$log" >&2
        exit 1
    fi
    echo 'GPUI Kit 的 Release 构建需要嵌入 DirectX 着色器字节码，正在写入仓库内置的 fxc 编译结果。'
    python3 - "$root" "$target_dir" "$target" <<'PY'
from pathlib import Path
import gzip
import hashlib
import json
import subprocess
import sys

root = Path(sys.argv[1])
target_dir = Path(sys.argv[2])
target = sys.argv[3]

metadata = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--filter-platform", target],
        cwd=root,
    )
)
crates = [package for package in metadata["packages"] if package["name"] == "gpui-pre-windows"]
if len(crates) != 1:
    raise SystemExit(f"期望解析到唯一的 gpui-pre-windows，实际是 {len(crates)} 个。")
crate = crates[0]
version = crate["version"]
source_dir = Path(crate["manifest_path"]).parent

manifest = json.loads((root / "tools/gpui-shaders/manifest.json").read_text(encoding="utf-8"))
entry = manifest.get("gpui-pre-windows", {}).get(version)
if entry is None:
    raise SystemExit(
        f"tools/gpui-shaders 里没有 gpui-pre-windows {version} 的着色器字节码；"
        "请用对应版本的 shaders.hlsl 重新生成并更新 manifest.json。"
    )
for name, expected in entry["shaders"].items():
    actual = hashlib.sha256((source_dir / "src" / name).read_bytes()).hexdigest()
    if actual != expected:
        raise SystemExit(
            f"gpui-pre-windows {version} 的 {name} 与内置着色器字节码不匹配，请重新生成。"
        )
blob = gzip.decompress((root / "tools/gpui-shaders" / entry["file"]).read_bytes())
if hashlib.sha256(blob).hexdigest() != entry["bytes_sha256"]:
    raise SystemExit(f"{entry['file']} 校验失败。")

out_root = target_dir / target / "release/build/gpui-pre-windows"
out_dirs = sorted(out_root.glob("*/out"))
if not out_dirs:
    raise SystemExit(f"Cargo 没有在 {out_root} 下创建 GPUI 的 OUT_DIR。")
for out_dir in out_dirs:
    (out_dir / "shaders_bytes.rs").write_bytes(blob)
print(f"已为 gpui-pre-windows {version} 写入着色器字节码（{len(out_dirs)} 个 OUT_DIR）。")
PY
    cargo build --release --target "$target" --bins "$@"
fi

"$root/tools/package-windows.sh" "$target"
