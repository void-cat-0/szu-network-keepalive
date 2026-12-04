use std::env;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "windows")]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(target_os = "windows")]
const RUN_VALUE: &str = "SZU Network Keepalive";

#[cfg(target_os = "linux")]
fn entry_path() -> PathBuf {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config")
        });
    config_home
        .join("autostart")
        .join("szu-network-keepalive.desktop")
}

pub fn supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

pub fn is_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        return std::process::Command::new("reg.exe")
            .args(["query", RUN_KEY, "/v", RUN_VALUE])
            .creation_flags(0x08000000)
            .output()
            .is_ok_and(|output| output.status.success());
    }
    #[cfg(target_os = "linux")]
    {
        entry_path().is_file()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    false
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        let mut command = std::process::Command::new("reg.exe");
        if enabled {
            let executable = env::current_exe().map_err(|error| error.to_string())?;
            let value = format!("\"{}\" --autostart", executable.display());
            command.args([
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f",
            ]);
        } else {
            if !is_enabled() {
                return Ok(());
            }
            command.args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]);
        }
        let output = command
            .creation_flags(0x08000000)
            .output()
            .map_err(|error| format!("无法运行 Windows 注册表命令：{error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }
    #[cfg(target_os = "linux")]
    {
        let path = entry_path();
        if enabled {
            let executable = env::current_exe().map_err(|error| error.to_string())?;
            let executable = executable.to_string_lossy();
            if executable.chars().any(|character| character.is_control()) {
                return Err("程序路径包含桌面启动项不支持的控制字符。".into());
            }
            let executable = executable
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
                .replace('`', "\\`")
                .replace('%', "%%");
            fs::create_dir_all(path.parent().unwrap()).map_err(|error| error.to_string())?;
            fs::write(
                path,
                format!(
                    "[Desktop Entry]\nType=Application\nName=SZU 校园网保活\nExec=\"{executable}\" --autostart\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
                ),
            )
            .map_err(|error| format!("无法写入桌面自启动项：{error}"))
        } else {
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("无法删除桌面自启动项：{error}")),
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = enabled;
        Err("当前平台暂不支持开机自启动。".into())
    }
}
