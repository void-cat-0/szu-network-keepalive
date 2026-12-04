use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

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

pub fn config_dir() -> PathBuf {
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

fn entry() -> Result<Entry, StoreError> {
    Entry::new(SERVICE, ACCOUNT)
        .map_err(|error| StoreError::Backend(format!("无法打开系统凭据存储：{error}")))
}

pub fn load_password() -> Result<Option<String>, StoreError> {
    match entry()?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(StoreError::Backend(format!("无法读取系统凭据：{error}"))),
    }
}

pub fn save_password(password: &str) -> Result<(), StoreError> {
    entry()?
        .set_password(password)
        .map_err(|error| StoreError::Backend(format!("无法保存系统凭据：{error}")))
}

pub fn delete_password() -> Result<(), StoreError> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(StoreError::Backend(format!("无法删除系统凭据：{error}"))),
    }
}

pub fn load_settings() -> Result<Option<SavedSettings>, StoreError> {
    let raw = match fs::read(settings_path()) {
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
