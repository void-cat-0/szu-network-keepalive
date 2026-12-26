//! 「设置 → 应用 → 已安装的应用」（旧称程序和功能）里的条目。
//!
//! Windows 的这张列表读的是卸载注册表项：
//! `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\<名字>`。
//! 不写它，用户就只能自己去找安装目录里的 `szu-net-setup.exe --uninstall`。

/// 注册表里这一项的位置（同时决定「应用」列表里的排序位置）。
pub const KEY_PATH: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\SzuNetworkKeepalive";

/// 显示名，和快捷方式、服务描述保持一致。
pub const DISPLAY_NAME: &str = "SZU 校园网保活";

/// 写入卸载条目。需要管理员（HKLM）。
pub fn install() -> Result<(), String> {
    platform::install()
}

/// 删掉卸载条目（不存在也算成功）。
pub fn remove() -> Result<(), String> {
    platform::remove()
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{DISPLAY_NAME, KEY_PATH};
    use crate::registry::{Key, LOCAL_MACHINE};
    use crate::{VERSION, service};

    pub fn install() -> Result<(), String> {
        let directory = service::install_dir();
        let setup = directory.join("szu-net-setup.exe");
        let quoted = |path: &std::path::Path| format!("\"{}\"", path.display());

        let key = Key::create(LOCAL_MACHINE, KEY_PATH)?;
        key.set_string("DisplayName", DISPLAY_NAME)?;
        key.set_string("DisplayVersion", VERSION)?;
        key.set_string("Publisher", "szu-network-keepalive")?;
        key.set_string("InstallLocation", &directory.display().to_string())?;
        key.set_string(
            "DisplayIcon",
            &format!("{},0", directory.join("szu-net-ui.exe").display()),
        )?;
        key.set_string(
            "UninstallString",
            &format!("{} --uninstall", quoted(&setup)),
        )?;
        key.set_string(
            "QuietUninstallString",
            &format!("{} --uninstall --quiet", quoted(&setup)),
        )?;
        key.set_dword("NoModify", 1)?;
        key.set_dword("NoRepair", 1)?;
        key.set_string(
            "InstallDate",
            &chrono::Local::now().format("%Y%m%d").to_string(),
        )?;
        key.set_dword("EstimatedSize", estimated_size(&directory) as u32)?;
        Ok(())
    }

    pub fn remove() -> Result<(), String> {
        crate::registry::delete_key(LOCAL_MACHINE, KEY_PATH);
        Ok(())
    }

    /// 安装目录里三个二进制加起来多少 KB（「应用」列表里显示的大小）。
    fn estimated_size(directory: &std::path::Path) -> u64 {
        let names = ["szu-net-engine.exe", "szu-net-ui.exe", "szu-net-setup.exe"];
        let bytes: u64 = names
            .iter()
            .filter_map(|name| std::fs::metadata(directory.join(name)).ok())
            .map(|meta| meta.len())
            .sum();
        bytes.div_ceil(1024)
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    pub fn install() -> Result<(), String> {
        Ok(())
    }

    pub fn remove() -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_name_is_not_empty() {
        assert!(!super::DISPLAY_NAME.trim().is_empty());
    }

    #[test]
    fn key_is_under_uninstall() {
        assert!(super::KEY_PATH.contains(r"CurrentVersion\Uninstall"));
    }
}
