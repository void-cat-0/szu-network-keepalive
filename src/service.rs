//! Windows 服务（SCM）：握手、安装/卸载、状态查询。
//!
//! `--service` 由 SCM 拉起时必须先完成握手（`StartServiceCtrlDispatcherW`），
//! 否则 `sc start` 会以 1053「服务没有及时响应」失败。手工在命令行里跑 `--service`
//! 时握手必然失败，调用方据此退回普通引擎。

use std::sync::atomic::{AtomicBool, Ordering};

pub const SERVICE_NAME: &str = "SzuNetworkKeepalive";
pub const DISPLAY_NAME: &str = "SZU 校园网保活";

/// 服务的安装/运行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    StartPending,
    Running,
    StopPending,
}

impl ServiceState {
    pub fn label(self) -> &'static str {
        match self {
            ServiceState::NotInstalled => "未安装",
            ServiceState::Stopped => "已停止",
            ServiceState::StartPending => "正在启动",
            ServiceState::Running => "运行中",
            ServiceState::StopPending => "正在停止",
        }
    }
}

/// SCM 的停止请求。
/// SCM 的停止信号。直接借用平台模块里那个静态标记——
/// 自己新建一个 AtomicBool 会和控制处理器置位的那一个不是同一个，`wait()` 就永远等不到。
pub struct Stop(&'static AtomicBool);

impl Stop {
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// 阻塞到 SCM 要求停止。
    pub fn wait(&self) {
        while !self.requested() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

pub fn status() -> ServiceState {
    platform::status()
}

/// 把当前 exe 复制到固定位置并注册为自动启动的服务，返回安装后的路径。
/// 把 `engine` 注册为自动启动的服务（文件由安装器放好）。
pub fn install_engine(engine: &std::path::Path) -> Result<(), String> {
    platform::install_engine(engine)
}

pub fn uninstall() -> Result<(), String> {
    platform::uninstall()
}

/// 停服务。没装时也算成功（升级覆盖文件前会调它）。
pub fn stop() -> Result<(), String> {
    platform::stop()
}

/// 启动已安装的服务（需要管理员）。
pub fn start() -> Result<(), String> {
    platform::start()
}

/// 普通用户就能做的启停：不碰服务配置、不提权。
///
/// 安装时已经把服务的 DACL 放开到“交互用户可启停/查询”，所以界面里点按钮
/// 不需要 UAC——而 UAC 会切到安全桌面，GPU 窗口在那之后容易出问题。
pub fn start_user() -> Result<(), String> {
    platform::start_user()
}

pub fn stop_user() -> Result<(), String> {
    platform::stop_user()
}

/// 服务是否随系统自动启动（安装时是延迟自动启动）。
pub fn auto_start() -> bool {
    platform::auto_start()
}

/// 改服务的启动方式：`true` 为自动（开机保活），`false` 为手动。
pub fn set_auto_start(auto: bool) -> Result<(), String> {
    platform::set_auto_start(auto)
}

/// 当前进程是否已经提权。
pub fn elevated() -> bool {
    platform::elevated()
}

/// 用 UAC 提权把当前 exe 以给定参数再拉起来。
pub fn elevate(arguments: &str) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    platform::elevate(&executable, arguments)
}

/// 用 UAC 提权把指定的 exe 以给定参数拉起来（界面用它调安装器的管理命令）。
pub fn elevate_exe(executable: &std::path::Path, arguments: &str) -> Result<(), String> {
    platform::elevate(executable, arguments)
}

/// 服务与界面二进制的安装目录。
pub fn install_dir() -> std::path::PathBuf {
    if cfg!(target_os = "windows") {
        std::path::PathBuf::from(
            std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into()),
        )
        .join("SZU Network Keepalive")
    } else {
        std::path::PathBuf::from("/opt/szu-network-keepalive")
    }
}

/// 以服务身份进入 SCM 主循环。返回 `false` 表示不是由 SCM 启动的。
pub fn serve(run: impl FnOnce(Stop) + Send + 'static) -> bool {
    platform::serve(run)
}

/// 报告服务已经可以对外服务。
pub fn report_running() {
    platform::report_running();
}

/// 报告服务已停止（在退出前调用，否则 SCM 会当成异常退出并触发重启）。
pub fn report_stopped() {
    platform::report_stopped();
}

/// 安装/卸载没有控制台可打印，用系统对话框告知结果。
pub fn message(text: &str) {
    platform::message(text);
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::Foundation::{ERROR_SERVICE_EXISTS, GetLastError};
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
        QueryServiceConfigW, QueryServiceStatusEx, RegisterServiceCtrlHandlerExW, SC_ACTION,
        SC_ACTION_RESTART, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
        SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONFIG_DESCRIPTION,
        SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW,
        SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOP,
        SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
        SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    };

    use super::{DISPLAY_NAME, SERVICE_NAME, ServiceState, Stop};

    static STOPPED: AtomicBool = AtomicBool::new(false);
    static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static NAME: OnceLock<Vec<u16>> = OnceLock::new();
    static ENTRY: Mutex<Option<Box<dyn FnOnce(Stop) + Send>>> = Mutex::new(None);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn name() -> &'static [u16] {
        NAME.get_or_init(|| wide(SERVICE_NAME))
    }

    fn close(handle: *mut c_void) {
        if !handle.is_null() {
            unsafe { CloseServiceHandle(handle) };
        }
    }

    fn set_status(state: u32, wait_hint: u32) {
        let handle = STATUS_HANDLE.load(Ordering::Relaxed) as SERVICE_STATUS_HANDLE;
        if handle.is_null() {
            return;
        }
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint,
        };
        unsafe { SetServiceStatus(handle, &status) };
    }

    unsafe extern "system" fn handler(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
        if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
            STOPPED.store(true, Ordering::Relaxed);
            set_status(SERVICE_STOP_PENDING, 3000);
        }
        0
    }

    unsafe extern "system" fn main(_: u32, _: *mut windows_sys::core::PWSTR) {
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(name().as_ptr(), Some(handler), std::ptr::null())
        };
        STATUS_HANDLE.store(handle as isize, Ordering::Relaxed);
        set_status(SERVICE_START_PENDING, 3000);
        let stop = Stop(&STOPPED);
        let run = ENTRY.lock().unwrap().take();
        if let Some(run) = run {
            run(stop);
        }
        set_status(SERVICE_STOPPED, 0);
    }

    pub fn serve(run: impl FnOnce(Stop) + Send + 'static) -> bool {
        *ENTRY.lock().unwrap() = Some(Box::new(run));
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name().as_ptr() as *mut u16,
                lpServiceProc: Some(main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: std::ptr::null_mut(),
                lpServiceProc: None,
            },
        ];
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) != 0 }
    }

    pub fn report_running() {
        set_status(SERVICE_RUNNING, 0);
    }

    pub fn report_stopped() {
        set_status(SERVICE_STOPPED, 0);
    }

    pub fn status() -> ServiceState {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return ServiceState::NotInstalled;
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS) };
        if service.is_null() {
            close(manager);
            return ServiceState::NotInstalled;
        }
        let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut needed = 0u32;
        let ok = unsafe {
            QueryServiceStatusEx(
                service,
                SC_STATUS_PROCESS_INFO,
                &mut status as *mut _ as *mut u8,
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        close(service);
        close(manager);
        if ok == 0 {
            return ServiceState::NotInstalled;
        }
        match status.dwCurrentState {
            SERVICE_RUNNING => ServiceState::Running,
            SERVICE_STOPPED => ServiceState::Stopped,
            SERVICE_START_PENDING => ServiceState::StartPending,
            SERVICE_STOP_PENDING => ServiceState::StopPending,
            _ => ServiceState::Stopped,
        }
    }

    pub fn install_engine(engine: &std::path::Path) -> Result<(), String> {
        let binary = wide(&format!("\"{}\"", engine.display()));

        let manager = unsafe {
            OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
            )
        };
        if manager.is_null() {
            return Err(format!(
                "无法打开服务管理器（需要管理员权限）：{}",
                std::io::Error::last_os_error()
            ));
        }
        let name = name();
        let display = wide(DISPLAY_NAME);
        let mut service = unsafe {
            CreateServiceW(
                manager,
                name.as_ptr(),
                display.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                binary.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if service.is_null() {
            let code = unsafe { GetLastError() };
            if code != ERROR_SERVICE_EXISTS {
                close(manager);
                return Err(format!("创建服务失败：错误 {code}"));
            }
            service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_ALL_ACCESS) };
            if service.is_null() {
                close(manager);
                return Err(format!("服务已存在但打不开：错误 {code}"));
            }
            let ok = unsafe {
                ChangeServiceConfigW(
                    service,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    binary.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    display.as_ptr(),
                )
            };
            if ok == 0 {
                close(service);
                close(manager);
                return Err("更新服务配置失败。".into());
            }
        }

        let description = wide("深圳大学校园网自动登录与保活（后台服务）");
        let description = SERVICE_DESCRIPTIONW {
            lpDescription: description.as_ptr() as *mut u16,
        };
        unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_DESCRIPTION,
                &description as *const _ as *const c_void,
            )
        };

        let delayed = SERVICE_DELAYED_AUTO_START_INFO {
            fDelayedAutostart: 1,
        };
        unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                &delayed as *const _ as *const c_void,
            )
        };

        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 15000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 60000,
            },
        ];
        let failures = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 3600,
            lpRebootMsg: std::ptr::null_mut(),
            lpCommand: std::ptr::null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                &failures as *const _ as *const c_void,
            )
        };

        // 让普通用户也能启停：界面里点按钮就不用再弹 UAC。
        grant_user_control(service);
        close(service);
        close(manager);
        // 交给 start()：它认得“卡在 STOP_PENDING 的旧进程”这种情况。
        super::start().map_err(|error| format!("服务已安装但启动失败：{error}"))
    }

    pub fn stop() -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器（需要管理员权限）。".into());
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_ALL_ACCESS) };
        if service.is_null() {
            close(manager);
            return Ok(());
        }
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
        if wait_stopped(50) {
            close(service);
            close(manager);
            return Ok(());
        }
        // 老版本的引擎收不到停止信号，会一直停在 STOP_PENDING；
        // 升级和界面上的“停止服务”都靠这一步兜底。
        set_failure_actions(service, false);
        close(service);
        close(manager);
        kill_engine();
        if wait_stopped(30) {
            return Ok(());
        }
        Err("停止服务失败：引擎进程没有响应。".into())
    }

    /// 放开服务的 DACL，让**普通用户**能启动/停止/查询它，但不能改它的配置。
    ///
    /// 界面里点“停止服务/启动服务”要么弹 UAC（会切到安全桌面，GPU 界面容易出事），
    /// 要么就得这么授权。授权范围只有 SERVICE_START / SERVICE_STOP / SERVICE_QUERY_STATUS /
    /// SERVICE_QUERY_CONFIG / SERVICE_ENUMERATE_DEPENDENTS / SERVICE_INTERROGATE / READ_CONTROL，
    /// **没有** SERVICE_CHANGE_CONFIG——否则任何用户都能把服务改成跑别的程序，等于提权。
    fn grant_user_control(service: *mut c_void) {
        use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows_sys::Win32::System::Services::SetServiceObjectSecurity;

        // CC=查询配置 LC=查询状态 SW=枚举依赖 RP=启动 WP=停止 LO=询问 RC=读权限
        const SDDL: &str = "D:(A;;CCLCSWRPWPLOCRRC;;;SY)\
(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)\
(A;;CCLCSWRPWPLOCRRC;;;IU)\
(A;;CCLCSWRPWPLOCRRC;;;SU)";
        let sddl: Vec<u16> = SDDL.encode_utf16().chain(Some(0)).collect();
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
        unsafe {
            SetServiceObjectSecurity(service, DACL_SECURITY_INFORMATION, descriptor);
            LocalFree(descriptor as HLOCAL);
        }
    }

    /// 装/卸失败重启策略。强制结束进程前必须先撤掉，否则 SCM 会把这次死亡
    /// 当成崩溃，5 秒后又把服务拉起来——“停止服务”就变成了停不下来。
    fn set_failure_actions(service: *mut c_void, enabled: bool) {
        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 15000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 60000,
            },
        ];
        let failures = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 3600,
            lpRebootMsg: std::ptr::null_mut(),
            lpCommand: std::ptr::null_mut(),
            cActions: if enabled { actions.len() as u32 } else { 0 },
            lpsaActions: if enabled {
                actions.as_mut_ptr()
            } else {
                std::ptr::null_mut()
            },
        };
        unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                &failures as *const _ as *const c_void,
            )
        };
    }

    /// 等 100ms×`rounds` 次，服务停下（或已经被删掉）就算成功。
    fn wait_stopped(rounds: u32) -> bool {
        for _ in 0..rounds {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if matches!(
                super::status(),
                ServiceState::Stopped | ServiceState::NotInstalled
            ) {
                return true;
            }
        }
        false
    }

    /// 直接结束引擎进程（服务卡在 STOP_PENDING 时的兜底）。
    fn kill_engine() {
        use std::os::windows::process::CommandExt as _;
        let _ = std::process::Command::new("taskkill.exe")
            .args(["/IM", "szu-net-engine.exe", "/F"])
            .creation_flags(0x08000000)
            .output();
    }

    pub fn start_user() -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器。".into());
        }
        let name = name();
        let service =
            unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS) };
        if service.is_null() {
            close(manager);
            return Err("找不到服务：可能还没安装。".into());
        }
        let started = unsafe { StartServiceW(service, 0, std::ptr::null()) != 0 };
        let error = unsafe { GetLastError() };
        close(service);
        close(manager);
        // 1056 = ERROR_SERVICE_ALREADY_RUNNING，不算失败。
        if !started && error != 1056 {
            return Err("启动服务失败：系统拒绝了这次请求。".into());
        }
        Ok(())
    }

    pub fn stop_user() -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器。".into());
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_STOP) };
        if service.is_null() {
            close(manager);
            return Err("找不到服务：可能还没安装。".into());
        }
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        let sent = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) != 0 };
        close(service);
        close(manager);
        if sent {
            Ok(())
        } else {
            Err("停止服务失败：系统拒绝了这次请求。".into())
        }
    }

    pub fn start() -> Result<(), String> {
        // 卡在启动中/停止中的服务没法 StartService，先把引擎结束掉。
        if matches!(
            super::status(),
            ServiceState::StopPending | ServiceState::StartPending
        ) {
            kill_engine();
            wait_stopped(30);
        }
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器（需要管理员权限）。".into());
        }
        let name = name();
        let service =
            unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS) };
        if service.is_null() {
            close(manager);
            return Err("找不到服务：可能还没安装。".into());
        }
        // 失败重启策略可能在上一次强制结束时被撤了，起之前装回去。
        set_failure_actions(service, true);
        let started = unsafe { StartServiceW(service, 0, std::ptr::null()) != 0 };
        let error = unsafe { GetLastError() };
        close(service);
        close(manager);
        // 1056 = ERROR_SERVICE_ALREADY_RUNNING，不算失败。
        if !started && error != 1056 {
            return match error {
                1060 => Err("找不到服务：可能还没安装。".into()),
                _ => Err("启动服务失败：系统拒绝了这次请求。".into()),
            };
        }
        if wait_running(25) {
            return Ok(());
        }
        // 引擎可能刚起来就退了：旧进程还攥着 instance.lock 时会这样。
        // 收拾干净再来一次。
        kill_engine();
        wait_stopped(20);
        start_once()
    }

    /// 只发一次 StartService，不做等待与重试。
    fn start_once() -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器（需要管理员权限）。".into());
        }
        let name = name();
        let service =
            unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS) };
        if service.is_null() {
            close(manager);
            return Err("找不到服务：可能还没安装。".into());
        }
        let started = unsafe { StartServiceW(service, 0, std::ptr::null()) != 0 };
        let error = unsafe { GetLastError() };
        close(service);
        close(manager);
        if started || error == 1056 {
            return Ok(());
        }
        Err(match error {
            1060 => "找不到服务：可能还没安装。".to_owned(),
            _ => "启动服务失败：系统拒绝了这次请求。".to_owned(),
        })
    }

    /// 等 100ms×`rounds` 次，确认服务真的跑起来了。
    fn wait_running(rounds: u32) -> bool {
        for _ in 0..rounds {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if super::status() == ServiceState::Running {
                return true;
            }
        }
        false
    }

    pub fn auto_start() -> bool {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return false;
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_CONFIG) };
        if service.is_null() {
            close(manager);
            return false;
        }
        let mut needed = 0u32;
        unsafe { QueryServiceConfigW(service, std::ptr::null_mut(), 0, &mut needed) };
        let auto = if needed == 0 {
            false
        } else {
            // u64 缓冲保证 QUERY_SERVICE_CONFIGW 所需的对齐。
            let mut buffer = vec![0u64; needed.div_ceil(8) as usize];
            let ok = unsafe {
                QueryServiceConfigW(service, buffer.as_mut_ptr().cast(), needed, &mut needed) != 0
            };
            ok && unsafe {
                (*(buffer.as_ptr() as *const QUERY_SERVICE_CONFIGW)).dwStartType
                    == SERVICE_AUTO_START
            }
        };
        close(service);
        close(manager);
        auto
    }

    pub fn set_auto_start(auto: bool) -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器（需要管理员权限）。".into());
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_CHANGE_CONFIG) };
        if service.is_null() {
            close(manager);
            return Err("找不到服务：可能还没安装。".into());
        }
        let start_type = if auto {
            SERVICE_AUTO_START
        } else {
            SERVICE_DEMAND_START
        };
        let changed = unsafe {
            ChangeServiceConfigW(
                service,
                SERVICE_NO_CHANGE,
                start_type,
                SERVICE_NO_CHANGE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            ) != 0
        };
        close(service);
        close(manager);
        if changed {
            Ok(())
        } else {
            Err("修改服务启动方式失败。".into())
        }
    }

    pub fn uninstall() -> Result<(), String> {
        let manager =
            unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if manager.is_null() {
            return Err("无法打开服务管理器（需要管理员权限）。".into());
        }
        let name = name();
        let service = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_ALL_ACCESS) };
        if service.is_null() {
            close(manager);
            return Err("服务没有安装。".into());
        }
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
        // 停不下来就先撤掉失败重启再强制结束，否则进程攥着 exe，删目录会失败。
        if !wait_stopped(50) {
            set_failure_actions(service, false);
            kill_engine();
            wait_stopped(30);
        }
        let deleted = unsafe { DeleteService(service) };
        let error = unsafe { GetLastError() };
        close(service);
        close(manager);
        if deleted == 0 {
            return Err(format!("删除服务失败：错误 {error}"));
        }
        Ok(())
    }

    pub fn elevated() -> bool {
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
    }

    pub fn elevate(executable: &std::path::Path, arguments: &str) -> Result<(), String> {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let verb = wide("runas");
        let file = wide(&executable.display().to_string());
        let parameters = wide(arguments);
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                parameters.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW 约定：返回值 > 32 表示成功。
        if result as isize <= 32 {
            return Err("需要管理员权限，操作已取消。".into());
        }
        Ok(())
    }

    pub fn message(text: &str) {
        let body = wide(text);
        let title = wide(DISPLAY_NAME);
        let icon = if text.contains("失败") || text.contains("错误") {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | icon,
            )
        };
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::{ServiceState, Stop};

    pub fn status() -> ServiceState {
        ServiceState::NotInstalled
    }

    pub fn install_engine(_engine: &std::path::Path) -> Result<(), String> {
        Err("Linux 请把引擎交给 systemd 托管（见 README 的 unit 示例）。".into())
    }

    pub fn uninstall() -> Result<(), String> {
        Err("Linux 请用 systemctl disable --now 停用 unit。".into())
    }

    pub fn stop() -> Result<(), String> {
        Err("Linux 请用 systemctl stop szu-keepalived。".into())
    }

    pub fn start() -> Result<(), String> {
        Err("Linux 请用 systemctl start szu-keepalived。".into())
    }

    pub fn start_user() -> Result<(), String> {
        Err("Linux 请用 systemctl start szu-keepalived。".into())
    }

    pub fn stop_user() -> Result<(), String> {
        Err("Linux 请用 systemctl stop szu-keepalived。".into())
    }

    pub fn auto_start() -> bool {
        false
    }

    pub fn set_auto_start(_auto: bool) -> Result<(), String> {
        Err("Linux 请用 systemctl enable/disable szu-keepalived。".into())
    }

    pub fn serve(_run: impl FnOnce(Stop) + Send + 'static) -> bool {
        false
    }

    pub fn report_running() {}

    pub fn report_stopped() {}

    pub fn elevated() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    pub fn elevate(_executable: &std::path::Path, _arguments: &str) -> Result<(), String> {
        Err("当前平台没有可提权安装的服务。".into())
    }

    pub fn message(text: &str) {
        println!("{text}");
    }
}
