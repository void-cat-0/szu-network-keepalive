# GPUI Windows 着色器字节码

`gpui-pre-windows` 在 Release 构建里通过 `include!(concat!(env!("OUT_DIR"), "/shaders_bytes.rs"))`
嵌入 8 个模块的 16 段 HLSL 编译结果（`vs_4_1` / `ps_4_1`）。它的 `build.rs` 只在 Windows
宿主上调用 `fxc.exe`，所以从 Linux 交叉编译到 `x86_64-pc-windows-gnu` 时这份文件不会生成。

这里保存从对应版本 `src/shaders.hlsl` 用 Windows SDK `fxc.exe /nologo /O3` 编译出的
`shaders_bytes.rs`（gzip 压缩），`tools/build-windows.sh` 会解压到 Cargo 的 OUT_DIR。

- `manifest.json` 按 `gpui-pre-windows` 版本记录：
  - `shaders.hlsl`、`alpha_correction.hlsl` 的 SHA-256；
  - 解压后 `shaders_bytes.rs` 的 SHA-256。
- 构建脚本会先用 `cargo metadata` 定位实际使用的 `gpui-pre-windows` 版本，核对源文件哈希和
  字节码哈希；版本不存在或哈希不符时直接报错，避免嵌入过期的着色器。

升级 `gpui-kit` 导致 `gpui-pre-windows` 版本变化（或 shader 源变化）时，重新生成：

1. 在装有 Windows SDK 的环境里对 crate 的 `src/shaders.hlsl` 跑 8 个模块 × 2 个入口：
   - 入口名 `<module>_vertex`，目标 `vs_4_1`，常量 `<MODULE>_VERTEX_BYTES`；
   - 入口名 `<module>_fragment`，目标 `ps_4_1`，常量 `<MODULE>_FRAGMENT_BYTES`；
   - 模块顺序：`quad`、`opaque_quad`、`shadow`、`path_tile`、`underline`、
     `monochrome_sprite`、`subpixel_sprite`、`polychrome_sprite`；
   - 参数：`fxc /nologo /T <profile> /E <entry> /Fh <header> /Vn <const> /O3 <shaders.hlsl>`。
2. 按 `gpui-pre-windows` 自己的 `generate_rust_binding` 格式把每个 `const BYTE ... = { ... };`
   转成 `const <CONST>: &[u8] = &[ ... ];`，按上面的顺序拼成 `shaders_bytes.rs`。
3. 用 gzip（`mtime=0`）压缩成 `gpui-pre-windows-<version>.rs.gz`，并更新 `manifest.json` 里的
   版本、shader 源哈希和 `bytes_sha256`。
