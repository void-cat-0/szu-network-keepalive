//! 给 Windows 二进制嵌图标和版本信息。
//!
//! 只在 Windows 目标上做，而且要有 `windres`（mingw 工具链自带）。
//! 交叉编译（`x86_64-pc-windows-gnu`）和 Windows 上的 GNU 工具链都能用；
//! MSVC 目标没有 windres，此时跳过——图标只是外观，不该让构建失败。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=res/app.ico");
    println!("cargo:rerun-if-changed=build.rs");

    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows") {
        return;
    }
    if target.contains("msvc") {
        println!("cargo:warning=MSVC 目标不嵌图标（需要 windres），产物外观会是默认图标。");
        return;
    }
    let Some(windres) = find_windres(&target) else {
        println!("cargo:warning=找不到 windres，跳过图标与版本信息。");
        return;
    };

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let script = out.join("app.rc");
    std::fs::write(&script, script_text()).unwrap();
    let object = out.join("app.res.o");

    let status = Command::new(&windres)
        .args(["--input-format=rc", "--output-format=coff", "-O", "coff"])
        .arg("-I")
        .arg("res")
        .arg("-i")
        .arg(&script)
        .arg("-o")
        .arg(&object)
        .status();
    match status {
        Ok(status) if status.success() => {
            println!("cargo:rustc-link-arg-bins={}", object.display());
        }
        _ => println!("cargo:warning=windres 编译资源失败，跳过图标与版本信息。"),
    }
}

/// `windres` 的候选名：目标三元组前缀的最准确，其次 PATH 上的通用名。
fn find_windres(target: &str) -> Option<String> {
    let mut candidates = Vec::new();
    if let Ok(named) = std::env::var("WINDRES") {
        candidates.push(named);
    }
    candidates.push(format!("{target}-windres"));
    if target.starts_with("x86_64") {
        candidates.push("x86_64-w64-mingw32-windres".to_owned());
    } else if target.starts_with("aarch64") {
        candidates.push("aarch64-w64-mingw32-windres".to_owned());
    } else if target.starts_with("i686") {
        candidates.push("i686-w64-mingw32-windres".to_owned());
    }
    candidates.push("windres".to_owned());
    candidates.into_iter().find(|name| works(name))
}

fn works(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// 资源脚本：图标 + 版本信息（资源管理器“属性 → 详细信息”里看到的那些）。
fn script_text() -> String {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let name = std::env::var("CARGO_PKG_DESCRIPTION")
        .unwrap_or_else(|_| "SZU 校园网保活".into())
        .replace('"', "");

    let icon = Path::new("res/app.ico");
    format!(
        r#"1 ICON "{icon}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "080404B0"
        BEGIN
            VALUE "FileDescription", "{name}"
            VALUE "FileVersion", "{version}"
            VALUE "ProductName", "{name}"
            VALUE "ProductVersion", "{version}"
            VALUE "OriginalFilename", "szu-net-ui.exe"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x804, 1200
    END
END
"#,
        icon = icon.display(),
    )
}
