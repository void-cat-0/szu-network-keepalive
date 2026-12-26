use std::env;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "windows")]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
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

/// 自启动项是否指向**当前这个 exe**。
///
/// 光看“值存不存在”不够：升级换了文件名或位置之后，旧值仍在注册表里，
/// 但它指向的文件已经没了，登录时静默失败——看起来就是“自启动丢了”。
pub fn is_enabled() -> bool {
    let Some(command) = registered_command() else {
        return false;
    };
    let Ok(executable) = env::current_exe() else {
        return false;
    };
    command
        .to_lowercase()
        .contains(&executable.display().to_string().to_lowercase())
}

/// 读出当前登记的命令行（没有登记时为 None）。
fn registered_command() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        crate::registry::Key::open(crate::registry::CURRENT_USER, RUN_KEY)
            .and_then(|key| key.string(RUN_VALUE))
    }
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string(entry_path()).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .map(|exec| exec.to_owned())
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

/// 升级或移动位置后，旧的自启动项还指向老路径。用户当初打开了它，
/// 这里就按原意图改写到当前 exe；返回是否真的改过。
pub fn heal_path() -> bool {
    let Some(command) = registered_command() else {
        return false;
    };
    let Ok(executable) = env::current_exe() else {
        return false;
    };
    if command
        .to_lowercase()
        .contains(&executable.display().to_string().to_lowercase())
    {
        return false;
    }
    set_enabled(true).is_ok()
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use crate::registry::{CURRENT_USER, Key};
        if enabled {
            let executable = env::current_exe().map_err(|error| error.to_string())?;
            let value = format!("\"{}\" --autostart", executable.display());
            Key::create(CURRENT_USER, RUN_KEY)?.set_string(RUN_VALUE, &value)
        } else {
            // 值不存在时 RegDeleteValueW 返回 ERROR_FILE_NOT_FOUND，忽略即可。
            if let Some(key) = Key::open(CURRENT_USER, RUN_KEY) {
                key.delete_value(RUN_VALUE);
            }
            Ok(())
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
