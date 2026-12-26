#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 安装器：把引擎与界面两个二进制装到位，并把引擎注册成服务。
//!
//! 分发时只有这一个 exe：打包脚本把 `szu-net-engine.exe` 和 `szu-net-ui.exe`
//! 追加到安装器末尾，再用 24 字节的尾部记录（魔数 + 两段长度）描述它们的位置，
//! 安装器从自身文件里读出来写到安装目录——不需要解压库，也不需要额外文件。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use szu_network_keepalive::{service, shortcut};

const MAGIC: &[u8; 8] = b"SZUNPKG1";
const FOOTER: u64 = 24;
const ENGINE_NAME: &str = "szu-net-engine.exe";
const UI_NAME: &str = "szu-net-ui.exe";
const SETUP_NAME: &str = "szu-net-setup.exe";
const LABEL: &str = "szu-net-setup";

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
    let value = |flag: &str| {
        arguments
            .iter()
            .position(|argument| argument == flag)
            .and_then(|index| arguments.get(index + 1))
            .map(String::as_str)
    };

    // 开发用：只把内嵌负载解出来，便于在非 Windows 上验证打包结果。
    if let Some(directory) = value("--extract-to") {
        let directory = Path::new(directory);
        match self_payload() {
            Ok(payload) => {
                let written = write_files(directory, &payload.engine, &payload.ui)
                    .and_then(|()| write_installer_copy(directory, payload.installer_len));
                match written {
                    Ok(()) => println!("已解出到 {}", directory.display()),
                    Err(error) => println!("解出失败：{error}"),
                }
            }
            Err(error) => println!("{error}"),
        }
        return;
    }

    // 装完之后才知道出了什么事：日志和引擎的 service.log 放在一起。
    szu_network_keepalive::storage::use_machine_scope();
    let task = Task::from(&arguments);

    // 从安装目录里的副本卸载时，自己正占着要删的目录：Windows 不允许删除运行中的
    // exe，最后那一步必然失败。所以先把本体复制到临时目录，由它来删。
    if matches!(task, Task::Uninstall) && !has("--relocated") && inside_install_dir() {
        match relocate_and_elevate(!has("--elevated")) {
            Ok(()) => return,
            Err(error) => {
                szu_network_keepalive::storage::append_startup(&format!(
                    "{LABEL}：搬到临时目录失败：{error}"
                ));
                // 搬不成也继续，至少把服务、快捷方式和注册表项清掉。
            }
        }
    }
    szu_network_keepalive::storage::append_startup(&format!(
        "{LABEL} v{}：开始{}",
        szu_network_keepalive::VERSION,
        task.label()
    ));
    // 安装与所有服务管理操作都要管理员；界面就是用这里的命令来停/启服务的。
    if !has("--elevated") && !service::elevated() {
        let mut forward: Vec<String> = arguments
            .iter()
            .filter(|argument| argument.as_str() != "--elevated")
            .map(|argument| quote(argument))
            .collect();
        forward.push("--elevated".to_owned());
        if let Err(error) = service::elevate(&forward.join(" ")) {
            service::message(&format!("需要管理员权限：{error}"));
        }
        return;
    }

    let result = task.run(value("--from-dir"));
    szu_network_keepalive::storage::append_startup(&format!(
        "{LABEL}：{}{}",
        task.label(),
        match &result {
            Ok(_) => "完成".to_owned(),
            Err(error) => format!("失败：{error}"),
        }
    ));
    if !has("--quiet") {
        service::message(&match &result {
            Ok(done) => done.clone(),
            Err(error) => format!("操作失败：{error}"),
        });
    }
    // 临时副本自己删自己：进程还在时删不掉，交给一个等两秒的 cmd。
    if has("--relocated") {
        schedule_self_delete();
    }
    if result.is_err() {
        std::process::exit(1);
    }
}

/// 命令行要管理的那件事。
enum Task {
    Install,
    Uninstall,
    StartService,
    StopService,
    SetAutoStart(bool),
}

impl Task {
    fn from(arguments: &[String]) -> Self {
        let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
        if has("--uninstall") {
            Task::Uninstall
        } else if has("--service-start") {
            Task::StartService
        } else if has("--service-stop") {
            Task::StopService
        } else if has("--service-auto") {
            Task::SetAutoStart(true)
        } else if has("--service-manual") {
            Task::SetAutoStart(false)
        } else {
            Task::Install
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Task::Install => "安装",
            Task::Uninstall => "卸载",
            Task::StartService => "启动服务",
            Task::StopService => "停止服务",
            Task::SetAutoStart(true) => "服务改为随系统启动",
            Task::SetAutoStart(false) => "服务改为手动启动",
        }
    }

    /// 跑完一件事，顺带给出要弹给用户的那段话。
    fn run(&self, from_dir: Option<&str>) -> Result<String, String> {
        match self {
            Task::Install => {
                let note = install_all(from_dir)?;
                Ok(format!(
                    "安装完成：后台服务已启动，桌面和开始菜单里都有快捷方式。\
                     想让它随登录启动托盘，打开界面后在「设置 → 登录时启动托盘」里打开“随登录启动”。{note}"
                ))
            }
            Task::Uninstall => {
                uninstall_all()?;
                Ok("已卸载：服务、快捷方式、程序文件和保存的账号密码都已清理。".to_owned())
            }
            Task::StartService => {
                service::start()?;
                Ok("服务已启动，保活恢复。".to_owned())
            }
            Task::StopService => {
                service::stop()?;
                Ok("服务已停止：保活暂停。重启电脑后是否自动恢复，取决于「服务随系统启动」的设置。"
                    .to_owned())
            }
            Task::SetAutoStart(true) => {
                service::set_auto_start(true)?;
                Ok("服务已设为随系统启动：开机就会自动保活。".to_owned())
            }
            Task::SetAutoStart(false) => {
                service::set_auto_start(false)?;
                Ok("服务已设为手动启动：开机不再自动保活，需要时在界面里重新启动服务。".to_owned())
            }
        }
    }
}

/// 转发参数时给带空格的路径加引号，ShellExecuteW 会把这一串再拆开。
fn quote(argument: &str) -> String {
    if argument.contains(' ') {
        format!("\"{argument}\"")
    } else {
        argument.to_owned()
    }
}

fn install_all(from_dir: Option<&str>) -> Result<String, String> {
    let directory = service::install_dir();
    let payload = match from_dir {
        Some(source) => {
            let source = Path::new(source);
            let read = |name: &str| {
                std::fs::read(source.join(name))
                    .map_err(|error| format!("读取 {name} 失败：{error}"))
            };
            Payload {
                engine: read(ENGINE_NAME)?,
                ui: read(UI_NAME)?,
                installer_len: 0,
            }
        }
        None => self_payload()?,
    };
    // 覆盖前先停掉正在跑的旧版本，否则文件被占用写不进去。
    // stop() 内部会把卡在 STOP_PENDING 的引擎强制结束；这里再兜一次手工启动的进程。
    if let Err(error) = service::stop() {
        szu_network_keepalive::storage::append_startup(&format!(
            "{LABEL}：停止旧服务失败：{error}"
        ));
    }
    kill_process(ENGINE_NAME);
    kill_process(UI_NAME);
    kill_stale_installer();
    write_files(&directory, &payload.engine, &payload.ui)?;
    service::install_engine(&directory.join(ENGINE_NAME))?;
    // 安装目录里的安装器本体放在最后写，而且写不进去也不算安装失败——
    // 它只是留给以后卸载用的副本，不该挡住真正要紧的东西。
    // 「设置 → 应用」里能看见、能卸载。写失败不该挡住安装。
    let programs_note = match szu_network_keepalive::programs::install() {
        Ok(()) => String::new(),
        Err(error) => {
            szu_network_keepalive::storage::append_startup(&format!(
                "{LABEL}：注册卸载条目失败：{error}"
            ));
            format!(
                "\n\n注意：没能写进「设置 → 应用」的列表（{error}），可以在安装目录里运行 {SETUP_NAME} --uninstall。"
            )
        }
    };
    let copy_note = match write_installer_copy(&directory, payload.installer_len) {
        Ok(()) => String::new(),
        Err(error) => {
            szu_network_keepalive::storage::append_startup(&format!(
                "{LABEL}：更新安装器副本失败：{error}"
            ));
            format!("\n\n注意：安装目录里的 {SETUP_NAME} 没能更新（{error}）。")
        }
    };
    // 快捷方式靠 PowerShell 生成，被策略拦掉时不该连累安装本身。
    let note = match shortcut::install(&directory.join(UI_NAME)) {
        Ok(()) => String::new(),
        Err(error) => {
            szu_network_keepalive::storage::append_startup(&format!("创建快捷方式失败：{error}"));
            format!("\n\n注意：桌面快捷方式没能创建（{error}），可以直接运行 {UI_NAME}。")
        }
    };
    Ok(format!("{note}{programs_note}{copy_note}"))
}

fn uninstall_all() -> Result<(), String> {
    service::uninstall()?;
    szu_network_keepalive::programs::remove()?;
    shortcut::remove()?;
    // 界面写的开机自启动项（HKCU Run）一并清掉，免得留在注册表里。
    let _ = szu_network_keepalive::startup::set_enabled(false);
    let _ = std::fs::remove_dir_all(szu_network_keepalive::storage::machine_dir());
    match std::fs::remove_dir_all(service::install_dir()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("删除安装目录失败：{error}")),
    }
}

fn write_files(directory: &Path, engine: &[u8], ui: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(directory).map_err(|error| format!("无法创建安装目录：{error}"))?;
    write_retrying(&directory.join(ENGINE_NAME), engine)?;
    write_retrying(&directory.join(UI_NAME), ui)?;
    Ok(())
}

/// 把安装器本体（不含内嵌负载）留一份到安装目录：以后卸载直接跑它。
fn write_installer_copy(directory: &Path, installer_length: usize) -> Result<(), String> {
    if installer_length == 0 {
        return Ok(());
    }
    let target = directory.join(SETUP_NAME);
    let current = std::env::current_exe().map_err(|error| error.to_string())?;
    // 正在运行的安装器就在安装目录里时，Windows 不允许覆盖运行中的 exe；
    // 而那个位置上的文件本来就是我们自己，没什么可写的。
    if target.as_os_str().eq_ignore_ascii_case(current.as_os_str()) {
        return Ok(());
    }
    let installer = installer_body(installer_length)?;
    write_retrying(&target, &installer)
}

/// 覆盖正在被占用的二进制时 Windows 报共享冲突（另一个程序正在使用此文件）。
/// 进程退出到句柄真正释放之间有个空档，所以退避重试而不是一次失败就放弃。
fn write_retrying(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..10 {
        match std::fs::write(path, bytes) {
            Ok(()) => return Ok(()),
            Err(error) => last = error.to_string(),
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    Err(format!(
        "写入 {} 失败：{last}。可能还有进程在用它，先退出程序或停止服务再试。",
        path.display()
    ))
}

/// 读自身前 `length` 字节，就是去掉负载后的安装器本体。
fn installer_body(length: usize) -> Result<Vec<u8>, String> {
    let path = std::env::current_exe().map_err(|error| error.to_string())?;
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    Ok(bytes[..length.min(bytes.len())].to_vec())
}

struct Payload {
    engine: Vec<u8>,
    ui: Vec<u8>,
    /// 安装器本体的长度（去掉负载后的前缀）。
    installer_len: usize,
}

/// 从自身文件末尾读出引擎与界面两个二进制。
fn self_payload() -> Result<Payload, String> {
    let path = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut file =
        std::fs::File::open(&path).map_err(|error| format!("无法打开安装器自身：{error}"))?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if length < FOOTER + 1 {
        return Err("这个安装器没有内嵌负载（开发构建？用 --from-dir 指定目录）。".into());
    }
    file.seek(SeekFrom::Start(length - FOOTER))
        .map_err(|error| error.to_string())?;
    let mut footer = [0u8; FOOTER as usize];
    file.read_exact(&mut footer)
        .map_err(|error| error.to_string())?;
    if &footer[..8] != MAGIC {
        return Err("这个安装器没有内嵌负载（开发构建？用 --from-dir 指定目录）。".into());
    }
    let engine_length = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let ui_length = u64::from_le_bytes(footer[16..24].try_into().unwrap());
    let ui_start = length
        .checked_sub(FOOTER + ui_length)
        .ok_or("内嵌负载已损坏")?;
    let engine_start = ui_start
        .checked_sub(engine_length)
        .ok_or("内嵌负载已损坏")?;
    let engine = read_range(&mut file, engine_start, engine_length)?;
    let ui = read_range(&mut file, ui_start, ui_length)?;
    Ok(Payload {
        engine,
        ui,
        installer_len: engine_start as usize,
    })
}

fn read_range(file: &mut std::fs::File, start: u64, length: u64) -> Result<Vec<u8>, String> {
    file.seek(SeekFrom::Start(start))
        .map_err(|error| error.to_string())?;
    let mut buffer = vec![0u8; length as usize];
    file.read_exact(&mut buffer)
        .map_err(|error| error.to_string())?;
    Ok(buffer)
}

/// 当前进程是不是从安装目录里跑起来的。
fn inside_install_dir() -> bool {
    let Some(current) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    current
        .as_os_str()
        .eq_ignore_ascii_case(service::install_dir().as_os_str())
}

/// 把本体复制到临时目录并以它重新运行（`--relocated`），原进程随即退出。
///
/// 卸载要删掉整个安装目录，而正在运行的 exe 删不掉；换个位置跑就能删干净。
/// `elevate` 为真时用 UAC 提权启动那份副本，避免多一次提权往返。
fn relocate_and_elevate(elevate: bool) -> Result<(), String> {
    let current = std::env::current_exe().map_err(|error| error.to_string())?;
    // 临时副本仍叫 szu-net-setup.exe：提权对话框里显示的是这个文件名，认得出是谁。
    let directory = std::env::temp_dir().join("szu-network-keepalive-uninstall");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("无法创建 {}：{error}", directory.display()))?;
    let temp = directory.join(SETUP_NAME);
    std::fs::copy(&current, &temp)
        .map_err(|error| format!("无法复制到 {}：{error}", temp.display()))?;

    let arguments = "--uninstall --relocated --elevated";
    if elevate {
        service::elevate_exe(&temp, arguments)
    } else {
        std::process::Command::new(&temp)
            .args(arguments.split(' '))
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("无法运行 {}：{error}", temp.display()))
    }
}

/// 结束后删除临时副本（它自己正占着文件，只能等进程退出后再删）。
fn schedule_self_delete() {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        let Ok(current) = std::env::current_exe() else {
            return;
        };
        if !current.starts_with(std::env::temp_dir()) {
            return;
        }
        let command = format!(
            "ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"",
            current.display()
        );
        let _ = std::process::Command::new("cmd.exe")
            .args(["/c", &command])
            .creation_flags(0x08000000)
            .spawn();
    }
}

/// 结束残留的安装器实例：卡在消息框上的旧实例会一直攥着自己的 exe，
/// 让新版本的安装器覆盖不了它。只杀别的，不杀自己。
fn kill_stale_installer() {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        let filter = format!("PID ne {}", std::process::id());
        let _ = std::process::Command::new("taskkill.exe")
            .args(["/IM", SETUP_NAME, "/F", "/FI", &filter])
            .creation_flags(0x08000000)
            .output();
    }
}

/// 结束指定文件名的进程（界面、或者没被服务托管的手工引擎）。
fn kill_process(name: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        let _ = std::process::Command::new("taskkill.exe")
            .args(["/IM", name, "/F"])
            .creation_flags(0x08000000)
            .output();
    }
    #[cfg(not(target_os = "windows"))]
    let _ = name;
}
