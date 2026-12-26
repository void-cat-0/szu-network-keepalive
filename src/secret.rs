//! 机器级密码的保护。
//!
//! 服务以 SYSTEM / root 运行，密码必须能在没有任何用户登录时解出来，所以不能用按
//! 用户加密的凭据管理器。Windows 首选 DPAPI-NG，保护描述符限定到 `SID=S-1-5-18`
//! （`NT AUTHORITY\SYSTEM`）：普通用户即使读到密文文件也解不开；管理员仍可通过接管
//! 服务拿到明文，这是本机权限模型的上限，不是实现缺陷。
//!
//! 有些机器上 DPAPI-NG 直接不可用（`NCryptProtectSecret` 返回 `NTE_ENCRYPTION_FAILURE`
//! 0x80090034），这时按下面的顺序降级，宁可降级也不要让用户存不下密码：
//!
//! 1. `SID=S-1-5-18` —— 只有 SYSTEM 能解。
//! 2. `LOCAL=user` —— 绑在 SYSTEM 自己的 DPAPI 密钥上，同样只有 SYSTEM 能解。
//! 3. 受限明文 —— 不做加密，改由 `secret.bin` 的 DACL 兜底（只给 SYSTEM 与管理员），
//!    普通用户依然读不到；这一步会写一行 `startup.log`，便于发现。
//!
//! 密文第一个字节是方案标记，解密时据此选路径。
//!
//! Linux 上服务是 root，`secret.bin` 以 0600 落在 `/var/lib` 下，只有 root 能读，
//! 因此这里不做额外加密（`protect` / `unprotect` 是恒等变换）。

/// 加密待保存的密码。
pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    platform::protect(plain)
}

/// 解出已保存的密码。
pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
    platform::unprotect(blob)
}

/// 把文件权限收紧到“只有 SYSTEM 和管理员”。DPAPI 不可用时这是唯一的屏障。
pub fn restrict(path: &std::path::Path) {
    platform::restrict(path)
}

/// 启动时自检一次：把实际可用的保护方案写进 `startup.log`。
///
/// 这件事只能在**服务进程里**做才有意义——保护方案取决于跑在哪个账户下，
/// 管理员命令行里测出来的结果和 SYSTEM 不一样。
pub fn log_self_check() {
    let text = match protect(b"szu-network-keepalive") {
        Ok(blob) => format!("密码保护：{}", scheme(&blob)),
        Err(error) => format!("密码保护：不可用（{error}）"),
    };
    crate::storage::append_startup(&text);
}

#[cfg(target_os = "windows")]
mod platform {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::Cryptography::{
        NCRYPT_SILENT_FLAG, NCryptCloseProtectionDescriptor, NCryptCreateProtectionDescriptor,
        NCryptProtectSecret, NCryptUnprotectSecret,
    };
    use windows_sys::Win32::Security::NCRYPT_DESCRIPTOR_HANDLE;
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PSECURITY_DESCRIPTOR,
    };

    use crate::storage;

    const TAG_SID: u8 = b'S';
    const TAG_LOCAL: u8 = b'L';
    const TAG_PLAIN: u8 = b'P';

    /// 依次尝试的 DPAPI-NG 描述符。
    const DESCRIPTORS: [(u8, &str); 2] = [(TAG_SID, "SID=S-1-5-18"), (TAG_LOCAL, "LOCAL=user")];

    /// `secret.bin` 的 DACL：只给 SYSTEM 与管理员，普通用户读写都不行。
    const SECRET_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

    fn descriptor_of(tag: u8) -> Option<&'static str> {
        DESCRIPTORS
            .iter()
            .find(|(candidate, _)| *candidate == tag)
            .map(|(_, text)| *text)
    }

    /// 密文用的是哪个方案，给自检和日志用。
    pub fn scheme(blob: &[u8]) -> &'static str {
        match blob.first() {
            Some(&TAG_SID) => "DPAPI-NG (SID=SYSTEM)",
            Some(&TAG_LOCAL) => "DPAPI-NG (LOCAL=user)",
            Some(&TAG_PLAIN) => "受限明文",
            _ => "未知",
        }
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        let mut last = String::new();
        for (tag, descriptor) in DESCRIPTORS {
            match protect_with(descriptor, plain) {
                Ok(mut blob) => {
                    blob.insert(0, tag);
                    if tag != TAG_SID {
                        storage::append_startup(&format!(
                            "密码保护：{descriptor} 可用（SID 描述符不可用，已降级）。"
                        ));
                    }
                    return Ok(blob);
                }
                Err(error) => last = error,
            }
        }
        // 这台机器的 DPAPI-NG 整体不可用：退回受限明文，靠 DACL 挡住普通用户。
        storage::append_startup(&format!(
            "密码保护：DPAPI-NG 不可用（{last}），改用受限权限的明文保存。"
        ));
        let mut blob = Vec::with_capacity(plain.len() + 1);
        blob.push(TAG_PLAIN);
        blob.extend_from_slice(plain);
        Ok(blob)
    }

    pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        let (tag, body) = blob
            .split_first()
            .ok_or_else(|| "保存的密码是空的。".to_owned())?;
        if *tag == TAG_PLAIN {
            return Ok(body.to_vec());
        }
        let descriptor =
            descriptor_of(*tag).ok_or_else(|| format!("无法识别保存的密码格式（{tag:#x}）。"))?;
        unprotect_with(descriptor, body)
    }

    fn open_descriptor(text: &str) -> Result<NCRYPT_DESCRIPTOR_HANDLE, String> {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let mut handle = std::ptr::null_mut();
        let status = unsafe { NCryptCreateProtectionDescriptor(wide.as_ptr(), 0, &mut handle) };
        if status < 0 {
            return Err(format!("无法创建保护描述符：{status:#x}"));
        }
        Ok(handle)
    }

    fn protect_with(text: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
        let descriptor = open_descriptor(text)?;
        let mut blob = std::ptr::null_mut();
        let mut blob_len = 0;
        let status = unsafe {
            NCryptProtectSecret(
                descriptor,
                NCRYPT_SILENT_FLAG,
                plain.as_ptr(),
                plain.len() as u32,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut blob,
                &mut blob_len,
            )
        };
        unsafe { NCryptCloseProtectionDescriptor(descriptor) };
        if status < 0 {
            return Err(format!("加密失败：{status:#x}"));
        }
        let bytes = unsafe { std::slice::from_raw_parts(blob, blob_len as usize) }.to_vec();
        unsafe { LocalFree(blob as HLOCAL) };
        Ok(bytes)
    }

    fn unprotect_with(text: &str, blob: &[u8]) -> Result<Vec<u8>, String> {
        let mut descriptor = open_descriptor(text)?;
        let mut plain = std::ptr::null_mut();
        let mut plain_len = 0;
        let status = unsafe {
            NCryptUnprotectSecret(
                &mut descriptor,
                NCRYPT_SILENT_FLAG,
                blob.as_ptr(),
                blob.len() as u32,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut plain,
                &mut plain_len,
            )
        };
        unsafe { NCryptCloseProtectionDescriptor(descriptor) };
        if status < 0 {
            return Err(format!("解密失败：{status:#x}"));
        }
        let bytes = unsafe { std::slice::from_raw_parts(plain, plain_len as usize) }.to_vec();
        unsafe { LocalFree(plain as HLOCAL) };
        Ok(bytes)
    }

    pub fn restrict(path: &std::path::Path) {
        let sddl: Vec<u16> = SECRET_SDDL.encode_utf16().chain(Some(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let mut length = 0u32;
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                &mut length,
            )
        };
        if ok == 0 {
            return;
        }
        let mut present: i32 = 0;
        let mut acl: *mut ACL = std::ptr::null_mut();
        let mut defaulted: i32 = 0;
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) };
        let mut name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            SetNamedSecurityInfoW(
                name.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null(),
            )
        };
        unsafe { LocalFree(descriptor as HLOCAL) };
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plain.to_vec())
    }

    pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        Ok(blob.to_vec())
    }

    pub fn restrict(_path: &std::path::Path) {}

    pub fn scheme(_blob: &[u8]) -> &'static str {
        "root 专属文件"
    }
}

/// 密文用的是哪个保护方案（只有 Windows 上有多种）。
pub fn scheme(blob: &[u8]) -> &'static str {
    platform::scheme(blob)
}

#[cfg(test)]
mod tests {
    #[test]
    fn protect_roundtrip() {
        let blob = super::protect("密码 password 123".as_bytes()).unwrap();
        assert_eq!(
            super::unprotect(&blob).unwrap(),
            "密码 password 123".as_bytes()
        );
    }

    #[test]
    fn scheme_is_reported() {
        let blob = super::protect(b"x").unwrap();
        assert!(!super::scheme(&blob).is_empty());
    }
}
