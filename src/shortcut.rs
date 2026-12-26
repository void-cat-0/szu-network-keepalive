//! 桌面与开始菜单快捷方式。
//!
//! 只有 Windows 上真正创建（其它平台是空操作）。快捷方式用系统自带的
//! `WScript.Shell` COM 对象生成，省得为 `IShellLinkW` 手写一套 vtable。

/// 快捷方式显示的名字。
pub const NAME: &str = "SZU 校园网保活";

/// 在公共桌面和「所有用户」的开始菜单里各放一个指向界面的快捷方式。
///
/// 装到公共位置而不是当前用户的桌面，这样同一台机器上每个登录用户都能找到它，
/// 卸载时也只需要删一次。
pub fn install(ui: &std::path::Path) -> Result<(), String> {
    platform::install(ui)
}

/// 删掉这两处快捷方式（不存在也算成功）。
pub fn remove() -> Result<(), String> {
    platform::remove()
}

#[cfg(target_os = "windows")]
mod platform {
    use std::path::{Path, PathBuf};

    use super::NAME;

    fn paths() -> Vec<PathBuf> {
        let public = std::env::var_os("PUBLIC").unwrap_or_else(|| "C:\\Users\\Public".into());
        let program_data =
            std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        vec![
            PathBuf::from(public)
                .join("Desktop")
                .join(format!("{NAME}.lnk")),
            PathBuf::from(program_data)
                .join("Microsoft\\Windows\\Start Menu\\Programs")
                .join(format!("{NAME}.lnk")),
        ]
    }

    pub fn install(ui: &Path) -> Result<(), String> {
        let work = ui.parent().unwrap_or(Path::new(""));
        for link in paths() {
            create(&link, ui, work)?;
        }
        Ok(())
    }

    pub fn remove() -> Result<(), String> {
        for link in paths() {
            match std::fs::remove_file(&link) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("删除 {} 失败：{error}", link.display())),
            }
        }
        Ok(())
    }

    fn create(link: &Path, target: &Path, work: &Path) -> Result<(), String> {
        let target = quote(target);
        let script = format!(
            "$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{}');\
             $s.TargetPath = '{target}';\
             $s.WorkingDirectory = '{}';\
             $s.IconLocation = '{target},0';\
             $s.Description = '{NAME}';\
             $s.Save()",
            quote(link),
            quote(work),
        );
        run(&script).map_err(|error| format!("创建 {} 失败：{error}", link.display()))
    }

    fn run(script: &str) -> Result<(), String> {
        use std::os::windows::process::CommandExt as _;
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .creation_flags(0x08000000)
            .output()
            .map_err(|error| format!("无法运行 PowerShell：{error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            "系统拒绝了这次操作".to_owned()
        } else {
            stderr
        })
    }

    /// PowerShell 单引号字符串里，单引号要写两遍。
    fn quote(path: &Path) -> String {
        path.display().to_string().replace('\'', "''")
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use std::path::Path;

    pub fn install(_ui: &Path) -> Result<(), String> {
        Ok(())
    }

    pub fn remove() -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn shortcut_name_is_not_empty() {
        assert!(!super::NAME.trim().is_empty());
    }
}
