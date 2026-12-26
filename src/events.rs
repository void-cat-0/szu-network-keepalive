//! 系统事件：休眠恢复与网络变化。
//!
//! 平台回调只做一件事：把 [`WAKE`] 里对应的位置真。保活等待循环每 500 ms 消费一次，
//! 触发提前检查；不再轮询路由表。

use std::sync::atomic::{AtomicU8, Ordering};

/// 平台事件：系统从休眠恢复，或网络发生变化（重连时两者常常一起到）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wake {
    pub resume: bool,
    pub network: bool,
}

impl Wake {
    pub const RESUME: Wake = Wake {
        resume: true,
        network: false,
    };
    pub const NETWORK: Wake = Wake {
        resume: false,
        network: true,
    };

    pub(crate) fn merge(self, other: Wake) -> Wake {
        Wake {
            resume: self.resume || other.resume,
            network: self.network || other.network,
        }
    }
}

const RESUME: u8 = 1;
const NETWORK: u8 = 2;

/// 平台事件留下的“该检查一次”记号。
static WAKE: AtomicU8 = AtomicU8::new(0);

/// 取走累计的事件记号。
pub fn take_wake() -> Option<Wake> {
    let bits = WAKE.swap(0, Ordering::Relaxed);
    (bits != 0).then_some(Wake {
        resume: bits & RESUME != 0,
        network: bits & NETWORK != 0,
    })
}

fn mark_wake(wake: Wake) {
    let mut bits = 0;
    if wake.resume {
        bits |= RESUME;
    }
    if wake.network {
        bits |= NETWORK;
    }
    WAKE.fetch_or(bits, Ordering::Relaxed);
}

/// 注册平台监听。进程内只执行一次，注册后一直有效。
pub fn install() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(platform::install);
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    };

    unsafe extern "system" fn on_power(_: *const c_void, event: u32, _: *const c_void) -> u32 {
        if event == PBT_APMRESUMEAUTOMATIC || event == PBT_APMRESUMESUSPEND {
            super::mark_wake(super::Wake::RESUME);
        }
        0
    }

    unsafe extern "system" fn on_interface(
        _: *const c_void,
        row: *const MIB_IPINTERFACE_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        // 断开也会通知；只有接口报告的 Connected 为真才值得提前检查。
        if !row.is_null() && unsafe { (*row).Connected } {
            super::mark_wake(super::Wake::NETWORK);
        }
    }

    pub fn install() {
        // 订阅和回调参数必须在注册期间一直有效，所以泄漏这一份；每个进程只做一次。
        let params: &'static DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
            Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(on_power),
                Context: std::ptr::null_mut(),
            }));
        let mut power_handle: HANDLE = std::ptr::null_mut();
        let mut network_handle: HANDLE = std::ptr::null_mut();
        unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                params as *const _ as HANDLE,
                &mut power_handle,
            );
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_interface),
                std::ptr::null(),
                false,
                &mut network_handle,
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use zbus::blocking::{Connection, Proxy};

    pub fn install() {
        watch_sleep();
        watch_network();
    }

    /// logind 在挂起/恢复前后各发一次 `PrepareForSleep(bool)`，`false` 表示已恢复。
    fn watch_sleep() {
        std::thread::spawn(|| {
            let Ok(connection) = Connection::system() else {
                return;
            };
            let Ok(manager) = Proxy::new(
                &connection,
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            ) else {
                return;
            };
            let Ok(signals) = manager.receive_signal("PrepareForSleep") else {
                return;
            };
            for message in signals {
                let sleeping = message.body().deserialize::<bool>().unwrap_or(true);
                if !sleeping {
                    super::mark_wake(super::Wake::RESUME);
                }
            }
        });
    }

    /// 直接订阅 netlink 的路由、地址和链路事件。
    fn watch_network() {
        std::thread::spawn(|| {
            let socket =
                unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE) };
            if socket < 0 {
                return;
            }
            let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
            address.nl_family = libc::AF_NETLINK as u16;
            address.nl_groups = (libc::RTMGRP_LINK
                | libc::RTMGRP_IPV4_IFADDR
                | libc::RTMGRP_IPV6_IFADDR
                | libc::RTMGRP_IPV4_ROUTE
                | libc::RTMGRP_IPV6_ROUTE) as u32;
            let bound = unsafe {
                libc::bind(
                    socket,
                    &address as *const _ as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            if bound < 0 {
                unsafe { libc::close(socket) };
                return;
            }
            let mut buffer = [0u8; 8192];
            loop {
                let read = unsafe {
                    libc::recv(
                        socket,
                        buffer.as_mut_ptr() as *mut libc::c_void,
                        buffer.len(),
                        0,
                    )
                };
                if read > 0 {
                    super::mark_wake(super::Wake::NETWORK);
                }
            }
        });
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod platform {
    pub fn install() {}
}
