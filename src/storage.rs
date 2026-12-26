use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use keyring::Entry;
use serde_json::{Value, json};

use crate::Mode;

const SERVICE: &str = "szu-network-keepalive";
const ACCOUNT: &str = "campus-network";

#[derive(Clone, Debug)]
pub struct SavedSettings {
    pub username: String,
    pub interval_minutes: f64,
    pub mode: Mode,
    pub remember_password: bool,
    pub keepalive_enabled: bool,
    pub retry_limit: u32,
    pub cooldown_minutes: f64,
}

impl Default for SavedSettings {
    fn default() -> Self {
        Self {
            username: String::new(),
            interval_minutes: 15.0,
            mode: Mode::Auto,
            remember_password: false,
            keepalive_enabled: false,
            retry_limit: 3,
            cooldown_minutes: 30.0,
        }
    }
}

#[derive(Debug)]
pub enum StoreError {
    Backend(String),
    File(String),
    Invalid(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Backend(message) | Self::File(message) | Self::Invalid(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for StoreError {}

/// 服务模式：配置、凭据、日志、端点全部落到机器级目录，由服务以 SYSTEM / root 写，
/// 普通用户只读。
static MACHINE_SCOPE: AtomicBool = AtomicBool::new(false);

/// 切到机器级目录。`--service` 角色在启动最开始时调用一次。
pub fn use_machine_scope() {
    MACHINE_SCOPE.store(true, Ordering::Relaxed);
}

fn machine_scope() -> bool {
    MACHINE_SCOPE.load(Ordering::Relaxed)
}

/// 机器级目录：Windows 在 `%ProgramData%`，Linux 在 `/var/lib`。
pub fn machine_dir() -> PathBuf {
    if cfg!(target_os = "windows") {
        PathBuf::from(env::var_os("PROGRAMDATA").unwrap_or_else(|| "C:\\ProgramData".into()))
            .join("szu-network-keepalive")
    } else {
        PathBuf::from("/var/lib/szu-network-keepalive")
    }
}

pub fn config_dir() -> PathBuf {
    if machine_scope() {
        return machine_dir();
    }
    let config_home = if cfg!(target_os = "windows") {
        PathBuf::from(env::var_os("APPDATA").unwrap_or_else(|| ".".into()))
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config")
            })
    };
    config_home.join("szu-network-keepalive")
}

fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

/// 服务模式的设置优先：界面只知道服务用的那份。
fn settings_paths() -> [PathBuf; 2] {
    [machine_dir().join("settings.json"), settings_path()]
}

const SERVICE_LOG: &str = "service.log";
const SERVICE_LOG_LIMIT: u64 = 1024 * 1024;
const SERVICE_LOG_BACKUPS: usize = 2;

/// 往机器级日志追加一行；超过 1 MiB 滚动成 `.1`、`.2`，总占用固定 3 MiB。
pub fn append_log(line: &str) {
    let directory = config_dir();
    let _ = fs::create_dir_all(&directory);
    let path = directory.join(SERVICE_LOG);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > SERVICE_LOG_LIMIT) {
        let _ = fs::remove_file(directory.join(format!("{SERVICE_LOG}.{SERVICE_LOG_BACKUPS}")));
        for index in (1..SERVICE_LOG_BACKUPS).rev() {
            let _ = fs::rename(
                directory.join(format!("{SERVICE_LOG}.{index}")),
                directory.join(format!("{SERVICE_LOG}.{}", index + 1)),
            );
        }
        let _ = fs::rename(&path, directory.join(format!("{SERVICE_LOG}.1")));
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = writeln!(file, "{line}");
}

const DUMP_FILE: &str = "http-dump.log";
const DUMP_LIMIT: u64 = 8 * 1024 * 1024;

/// 调试构建下把完整响应追加到 http-dump.log；文件超过 8 MiB 时从头重写。
pub fn append_dump(entry: &str) {
    let path = config_dir().join(DUMP_FILE);
    let _ = fs::create_dir_all(config_dir());
    let oversize = fs::metadata(&path).is_ok_and(|meta| meta.len() > DUMP_LIMIT);
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if oversize {
        options.truncate(true);
    } else {
        options.append(true);
    }
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    let _ = file.write_all(entry.as_bytes());
}

const STARTUP_LOG: &str = "startup.log";
const STARTUP_LOG_LIMIT: u64 = 256 * 1024;

/// 启动阶段的诊断日志。开机自启时界面不出现，出问题只能靠这个文件。
pub fn append_startup(message: &str) {
    let path = config_dir().join(STARTUP_LOG);
    let _ = fs::create_dir_all(config_dir());
    let oversize = fs::metadata(&path).is_ok_and(|meta| meta.len() > STARTUP_LOG_LIMIT);
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if oversize {
        options.truncate(true);
    } else {
        options.append(true);
    }
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let _ = writeln!(file, "{stamp} {message}");
}

/// 把崩溃写进 startup.log——GUI 与服务都没有控制台可看。
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        append_startup(&format!("崩溃：{info}"));
        previous(info);
    }));
}

fn entry() -> Result<Entry, StoreError> {
    Entry::new(SERVICE, ACCOUNT)
        .map_err(|error| StoreError::Backend(format!("无法打开系统凭据存储：{error}")))
}

/// 服务模式下的密码：机器级文件 + DPAPI-NG（仅 SYSTEM 可解）/ root 0600。
const SECRET_FILE: &str = "secret.bin";

fn secret_path() -> PathBuf {
    config_dir().join(SECRET_FILE)
}

fn load_machine_password() -> Result<Option<String>, StoreError> {
    let bytes = match fs::read(secret_path()) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::File(format!("无法读取已保存的密码：{error}"))),
    };
    let plain = crate::secret::unprotect(&bytes)
        .map_err(|error| StoreError::Backend(format!("无法解密已保存的密码：{error}")))?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| StoreError::Backend("已保存的密码不是有效文本。".into()))
}

fn save_machine_password(password: &str) -> Result<(), StoreError> {
    let _ = fs::create_dir_all(config_dir());
    let blob = crate::secret::protect(password.as_bytes())
        .map_err(|error| StoreError::Backend(format!("无法加密要保存的密码：{error}")))?;
    let path = secret_path();
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| StoreError::File(format!("无法写入已保存的密码：{error}")))?;
    file.write_all(&blob)
        .map_err(|error| StoreError::File(format!("无法写入已保存的密码：{error}")))?;
    drop(file);
    // Windows 上 DPAPI 可能不可用（那时落盘的是受限明文），DACL 是最后一道屏障：
    // 只给 SYSTEM 与管理员，普通用户读都读不到。
    crate::secret::restrict(&path);
    Ok(())
}

fn delete_machine_password() -> Result<(), StoreError> {
    match fs::remove_file(secret_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StoreError::File(format!("无法删除已保存的密码：{error}"))),
    }
}

/// 用户级密码（凭据管理器）。界面读它来预填输入框。
pub fn load_user_password() -> Result<Option<String>, StoreError> {
    match entry()?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(StoreError::Backend(format!("无法读取系统凭据：{error}"))),
    }
}

pub fn load_password() -> Result<Option<String>, StoreError> {
    if machine_scope() {
        load_machine_password()
    } else {
        load_user_password()
    }
}

pub fn save_password(password: &str) -> Result<(), StoreError> {
    if machine_scope() {
        return save_machine_password(password);
    }
    entry()?
        .set_password(password)
        .map_err(|error| StoreError::Backend(format!("无法保存系统凭据：{error}")))
}

pub fn delete_password() -> Result<(), StoreError> {
    if machine_scope() {
        return delete_machine_password();
    }
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(StoreError::Backend(format!("无法删除系统凭据：{error}"))),
    }
}

pub fn load_settings() -> Result<Option<SavedSettings>, StoreError> {
    for path in settings_paths() {
        if let Some(saved) = read_settings(&path)? {
            return Ok(Some(saved));
        }
    }
    Ok(None)
}

fn read_settings(path: &std::path::Path) -> Result<Option<SavedSettings>, StoreError> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::File(format!("无法读取设置文件：{error}"))),
    };
    let value: Value = serde_json::from_slice(&raw)
        .map_err(|error| StoreError::Invalid(format!("设置文件格式无效：{error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| StoreError::Invalid("设置文件格式无效。".into()))?;
    let mode = match object.get("mode").and_then(Value::as_str).unwrap_or("auto") {
        "teaching" => Mode::Teaching,
        "dorm" => Mode::Dorm,
        _ => Mode::Auto,
    };
    Ok(Some(SavedSettings {
        username: object
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        interval_minutes: object
            .get("interval_minutes")
            .and_then(Value::as_f64)
            .unwrap_or(15.0),
        mode,
        remember_password: object
            .get("remember_password")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        keepalive_enabled: object
            .get("keepalive_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        retry_limit: object
            .get("retry_limit")
            .and_then(Value::as_u64)
            .map_or(3, |value| value.clamp(3, 10) as u32),
        cooldown_minutes: object
            .get("cooldown_minutes")
            .and_then(Value::as_f64)
            .unwrap_or(30.0)
            .clamp(10.0, 60.0),
    }))
}

pub fn save_settings(settings: &SavedSettings) -> Result<(), StoreError> {
    let path = settings_path();
    let directory = path.parent().unwrap();
    fs::create_dir_all(directory)
        .map_err(|error| StoreError::File(format!("无法创建设置目录：{error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| StoreError::File(format!("无法设置设置目录权限：{error}")))?;
    }

    let mode = match settings.mode {
        Mode::Auto => "auto",
        Mode::Teaching => "teaching",
        Mode::Dorm => "dorm",
    };
    let bytes = serde_json::to_vec_pretty(&json!({
        "version": 1,
        "username": settings.username,
        "interval_minutes": settings.interval_minutes,
        "mode": mode,
        "remember_password": settings.remember_password,
        "keepalive_enabled": settings.keepalive_enabled,
        "retry_limit": settings.retry_limit,
        "cooldown_minutes": settings.cooldown_minutes,
    }))
    .unwrap();
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| StoreError::File(format!("无法写入设置文件：{error}")))?;
    file.write_all(&bytes)
        .map_err(|error| StoreError::File(format!("无法写入设置文件：{error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| StoreError::File(format!("无法设置设置文件权限：{error}")))?;
    }
    Ok(())
}
