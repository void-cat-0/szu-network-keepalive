//! 注册表的最小封装（仅 Windows）。
//!
//! 之前写卸载条目、读写开机自启项都是调 `reg.exe` 再解析它的文本输出：慢（每写一个值
//! 起一个进程）、脆（`split("REG_SZ")` 换个系统语言或值里带这几个字就解析错）、
//! 还可能被组策略禁用 reg.exe。windows-sys 早就在用，注册表只是多开一个 feature。
//!
//! 这里只包一层：开/建键、读写字符串与 DWORD、删值、删键。句柄用 `Drop` 关掉。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, KEY_READ, KEY_WOW64_64KEY, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};

pub use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER as CURRENT_USER, HKEY_LOCAL_MACHINE as LOCAL_MACHINE,
};

/// 一个打开着的注册表键；离开作用域自动关闭。
pub struct Key(HKEY);

impl Key {
    /// 打开已有键，不存在时返回 `None`。
    pub fn open(root: HKEY, path: &str) -> Option<Self> {
        let path = wide(path);
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                root,
                path.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        (status == ERROR_SUCCESS).then_some(Self(handle))
    }

    /// 打开或创建键（写权限）。
    pub fn create(root: HKEY, path: &str) -> Result<Self, String> {
        let original = path.to_owned();
        let path = wide(path);
        let mut handle = std::ptr::null_mut();
        let mut disposition = 0u32;
        let status = unsafe {
            RegCreateKeyExW(
                root,
                path.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE | KEY_WOW64_64KEY,
                std::ptr::null(),
                &mut handle,
                &mut disposition,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("无法打开注册表键 {original}：错误 {status}"));
        }
        Ok(Self(handle))
    }

    pub fn set_string(&self, name: &str, value: &str) -> Result<(), String> {
        let name = wide(name);
        let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        self.set(
            &name,
            REG_SZ,
            data.as_ptr() as *const c_void,
            (data.len() * 2) as u32,
        )
    }

    pub fn set_dword(&self, name: &str, value: u32) -> Result<(), String> {
        let name = wide(name);
        self.set(&name, REG_DWORD, &value as *const u32 as *const c_void, 4)
    }

    /// 读一个字符串值；值不存在或类型不对时返回 `None`。
    pub fn string(&self, name: &str) -> Option<String> {
        let name = wide(name);
        let mut kind = 0u32;
        let mut bytes = 0u32;
        // 先问长度：lpData 传空、lpcbData 非空时返回所需字节数。
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                std::ptr::null_mut(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS || kind != REG_SZ || bytes == 0 {
            return None;
        }
        let mut data = vec![0u8; bytes as usize];
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let wide_value: Vec<u16> = data
            .chunks_exact(2)
            .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        Some(String::from_utf16_lossy(&wide_value))
    }

    /// 删一个值；不存在不算错误。
    pub fn delete_value(&self, name: &str) {
        let name = wide(name);
        unsafe { RegDeleteValueW(self.0, name.as_ptr()) };
    }

    fn set(&self, name: &[u16], kind: u32, data: *const c_void, bytes: u32) -> Result<(), String> {
        let status =
            unsafe { RegSetValueExW(self.0, name.as_ptr(), 0, kind, data as *const u8, bytes) };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("写入注册表值失败：错误 {status}"))
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

/// 删掉整个键（含其中的值）。不存在也算成功。
pub fn delete_key(root: HKEY, path: &str) {
    let wide_path = wide(path);
    let status = unsafe { RegDeleteKeyW(root, wide_path.as_ptr()) };
    debug_assert!(
        status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND,
        "删除注册表键 {path} 失败：错误 {status}"
    );
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_under_current_user() {
        let path = r"Software\szu-network-keepalive\registry-test";
        let key = Key::create(CURRENT_USER, path).expect("建键");
        key.set_string("Text", "值 with spaces").expect("写字符串");
        key.set_dword("Number", 42).expect("写 DWORD");
        assert_eq!(key.string("Text").as_deref(), Some("值 with spaces"));
        key.delete_value("Text");
        key.delete_value("Number");
        drop(key);
        delete_key(CURRENT_USER, path);
    }
}
