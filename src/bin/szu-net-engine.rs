#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 后台引擎：系统服务形态，无界面。

use std::sync::Arc;

use szu_network_keepalive::session::{Command, Session};
use szu_network_keepalive::storage;

const LABEL: &str = "szu-net-engine";

/// 引擎进程的句柄：命令入口 + 端点服务端（活着就一直持有）。
struct EngineHandle {
    _commands: szu_network_keepalive::session::CommandSender,
    _server: Arc<szu_network_keepalive::ipc::Server>,
}

/// 起引擎。只有服务角色会用到。
fn start_engine() -> Option<EngineHandle> {
    use szu_network_keepalive::storage::append_startup;

    let Some(engine_lock) = szu_network_keepalive::instance::acquire() else {
        // 上一个引擎还没退干净时会出现：启动失败必须留下原因，否则只能看到服务起不来。
        append_startup(&format!("{LABEL}：已有引擎实例在运行，本次启动放弃。"));
        return None;
    };
    storage::install_panic_hook();
    append_startup(&format!(
        "启动：{LABEL} v{}",
        szu_network_keepalive::VERSION
    ));
    szu_network_keepalive::secret::log_self_check();
    szu_network_keepalive::events::install();

    let session = Session::start();
    let commands = session.sender();
    let server = match szu_network_keepalive::ipc::Server::bind() {
        Ok(server) => Arc::new(server),
        Err(error) => {
            append_startup(&format!("无法监听本机端口：{error}"));
            return None;
        }
    };
    server.spawn(commands.clone());

    // 状态：推给所有界面。托盘在界面进程里。
    let changes = session.changes.clone();
    let broadcast = server.clone();
    std::thread::spawn(move || {
        while let Ok(state) = changes.recv_blocking() {
            broadcast.publish(state);
        }
    });

    commands.send(Command::Restore);
    // 锁要跟着引擎活到进程结束。
    std::mem::forget(engine_lock);
    Some(EngineHandle {
        _commands: commands,
        _server: server,
    })
}

fn main() {
    storage::use_machine_scope();
    let dispatched = szu_network_keepalive::service::serve(|stop| {
        if start_engine().is_none() {
            return;
        }
        szu_network_keepalive::service::report_running();
        stop.wait();
        szu_network_keepalive::service::report_stopped();
        // 立刻删掉端点再退出：报到 SCM 之后进程就该结束，
        // 而会话线程可能正睡在几分钟的等待里，不能指望它处理 Shutdown。
        szu_network_keepalive::ipc::remove_endpoint();
    });
    if !dispatched && start_engine().is_some() {
        loop {
            std::thread::park();
        }
    }
}
