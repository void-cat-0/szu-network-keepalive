//! 进程级唯一性。
//!
//! 身份是「用户 + 配置目录里的锁文件」（引擎 `instance.lock`、界面 `ui.lock`），
//! 与可执行文件路径、版本号都无关，所以换一个新版本的 exe 再启动，仍然会被已经
//! 在运行的旧版本挡住。锁由操作系统持有，进程退出（含崩溃）时自动释放。

use std::fs::{File, OpenOptions};

use crate::storage;

const ENGINE_LOCK: &str = "instance.lock";
const UI_LOCK: &str = "ui.lock";
const SHOW_REQUEST: &str = "show.request";

/// 持有它就代表本进程是唯一实例；随 `File` 一起在进程退出时释放。
pub struct Instance {
    /// 锁文件。建不出文件或锁不上时为空——那种情况下放行，不让文件系统挡住启动。
    _lock: Option<File>,
}

/// 引擎的唯一性：已有引擎在运行时返回 `None`。
pub fn acquire() -> Option<Instance> {
    lock(ENGINE_LOCK)
}

/// 界面的唯一性：已经开着一个界面时返回 `None`。
pub fn acquire_ui() -> Option<Instance> {
    lock(UI_LOCK)
}

fn lock(name: &str) -> Option<Instance> {
    let path = storage::config_dir().join(name);
    let _ = std::fs::create_dir_all(storage::config_dir());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .ok();
    match file.as_ref().map(File::try_lock) {
        Some(Err(std::fs::TryLockError::WouldBlock)) => None,
        _ => Some(Instance { _lock: file }),
    }
}

/// 请已经开着的界面把窗口叫出来。
pub fn request_show() {
    let _ = std::fs::write(storage::config_dir().join(SHOW_REQUEST), b"show");
}

/// 取走一次“请打开窗口”的请求。
pub fn take_show_request() -> bool {
    std::fs::remove_file(storage::config_dir().join(SHOW_REQUEST)).is_ok()
}
