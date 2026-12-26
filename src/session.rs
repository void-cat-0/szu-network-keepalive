//! 保活会话：与界面无关的引擎核心。
//!
//! 界面只做两件事：发 [`Command`]、收 [`State`] 快照。阶段、检查结果、退避、
//! 日志、凭据与设置的持久化都在这里。把它搬进独立进程时，只要把这两个通道
//! 换成 IPC，界面一侧不用再改结构。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::{Deserialize, Serialize};
use smol::channel::{Receiver, Sender, unbounded};

use crate::storage::{self, SavedSettings};
use crate::{
    CheckResult, CheckSnapshot, CheckState, InternetState, LoginAttempt, Mode, Portal, Settings,
    WakeCause, check_once, wait_for_next_check,
};

/// 日志条数上限。
const LOG_LINES: usize = 200;
/// 单条日志上限。
const LOG_LINE_BYTES: usize = 16 * 1024;

/// 保活参数：与账号密码无关、改了对下一轮立即生效的那几项。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tuning {
    pub mode: Mode,
    pub interval: Duration,
    pub retry_limit: u32,
    pub cooldown: Duration,
}

/// 一条运行日志。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEntry {
    pub at: String,
    pub text: String,
}

impl LogEntry {
    fn new(text: impl Into<String>) -> Self {
        Self {
            at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            text: text.into(),
        }
    }
}

/// 界面发给会话的命令。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    /// 用界面填好的设置登录并开始保活。
    Login {
        settings: Settings,
        remember_password: bool,
    },
    /// 沿用已保存的设置恢复保活（启动时用）。
    Restore,
    /// 用已保存的账号密码登录，忽略上次是否注销（托盘“登录”）。
    LoginSaved,
    /// 立即检查一次；正在保活时只是打断等待。`settings` 是界面当前的输入。
    CheckNow { settings: Option<Settings> },
    /// 改保活参数（区域、间隔、失败次数、冷却）。运行中改会重开一轮。
    Tune(Tuning),
    /// 改后台服务是否随系统启动。服务自己就是 SYSTEM，改自己的配置不需要提权。
    SetServiceAutoStart(bool),
    /// 停止保活，回到登录阶段。
    Logout,
    /// 界面自己产生的一条日志（托盘不可用、导出路径等）。
    Note(String),
    /// 清空运行日志。
    ClearLogs,
    /// 让引擎退出（用户级引擎由界面顺手关掉；服务由服务管理器停）。
    Shutdown,
}

/// 会话对外暴露的状态快照。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    /// 是否处于保活阶段。
    pub running: bool,
    pub checking: bool,
    pub last_result: Option<CheckResult>,
    pub last_check: Option<String>,
    pub internet: InternetState,
    pub login_error: Option<String>,
    /// 服务里是否已经有可用的密码（界面据此把密码框留空也能登录）。
    pub has_password: bool,
    /// 当前生效的认证区域。
    #[serde(default)]
    pub mode: Mode,
    /// 当前生效的检查间隔（分钟）。
    #[serde(default)]
    pub interval_minutes: f64,
    /// 引擎的版本号；界面拿它跟自己比。
    #[serde(default)]
    pub version: String,
    pub logs: Vec<LogEntry>,
    /// 日志序号，界面用它在列表被截断时也能发现“有新日志”。
    pub log_sequence: u64,
}

/// 只发命令的一端：托盘、IPC 服务端用它驱动同一个会话。
#[derive(Clone)]
pub struct CommandSender(Sender<Incoming>);

impl CommandSender {
    pub fn send(&self, command: Command) {
        let _ = self.0.try_send(Incoming::Command(command));
    }
}

/// 会话句柄：发命令、收状态快照。
pub struct Session {
    commands: Sender<Incoming>,
    pub changes: Receiver<Arc<State>>,
}

impl Session {
    /// 起一个后台线程跑会话，立刻返回句柄。
    pub fn start() -> Self {
        let (commands, inbox) = unbounded::<Incoming>();
        let (changes, updates) = unbounded::<Arc<State>>();
        let worker_commands = commands.clone();
        std::thread::spawn(move || Engine::new(worker_commands, changes).run(inbox));
        Self {
            commands,
            changes: updates,
        }
    }

    pub fn login(&self, settings: Settings, remember_password: bool) {
        self.send(Command::Login {
            settings,
            remember_password,
        });
    }

    pub fn restore(&self) {
        self.send(Command::Restore);
    }

    pub fn check_now(&self, settings: Option<Settings>) {
        self.send(Command::CheckNow { settings });
    }

    pub fn logout(&self) {
        self.send(Command::Logout);
    }

    pub fn clear_logs(&self) {
        self.send(Command::ClearLogs);
    }

    /// 供 IPC 服务端使用：同一个会话的另一个命令入口。
    pub fn sender(&self) -> CommandSender {
        CommandSender(self.commands.clone())
    }

    pub fn note(&self, text: impl Into<String>) {
        self.send(Command::Note(text.into()));
    }

    fn send(&self, command: Command) {
        let _ = self.commands.try_send(Incoming::Command(command));
    }
}

/// 会话线程收到的东西：界面命令，或检查线程的回报。
enum Incoming {
    Command(Command),
    Worker(WorkerEvent),
}

/// 检查线程回报。`generation` 用来丢掉上一轮会话迟到的消息。
enum WorkerEvent {
    Snapshot {
        generation: u64,
        snapshot: CheckSnapshot,
    },
    Round {
        generation: u64,
        cause: WakeCause,
    },
    Failed {
        generation: u64,
        error: String,
    },
}

struct Engine {
    commands: Sender<Incoming>,
    changes: Sender<Arc<State>>,
    state: State,
    settings: Option<Settings>,
    remember_password: bool,
    stop: Option<Arc<AtomicBool>>,
    check_signal: Option<Arc<AtomicBool>>,
    generation: u64,
}

impl Engine {
    fn new(commands: Sender<Incoming>, changes: Sender<Arc<State>>) -> Self {
        let mut engine = Self {
            commands,
            changes,
            state: State {
                version: crate::VERSION.to_owned(),
                ..State::default()
            },
            settings: None,
            remember_password: false,
            stop: None,
            check_signal: None,
            generation: 0,
        };
        engine.log(format!("欢迎使用 SZU 校园网保活 v{}。", crate::VERSION));
        engine.publish();
        engine
    }

    fn run(mut self, inbox: Receiver<Incoming>) {
        while let Ok(incoming) = inbox.recv_blocking() {
            // 收到什么命令写一行文件日志：界面上“点了没反应”时，先看命令到底有没有到。
            if let Incoming::Command(command) = &incoming {
                let label = match command {
                    Command::Login { .. } => "Login",
                    Command::Restore => "Restore",
                    Command::LoginSaved => "LoginSaved",
                    Command::CheckNow { .. } => "CheckNow",
                    Command::Tune(_) => "Tune",
                    Command::SetServiceAutoStart(_) => "SetServiceAutoStart",
                    Command::Logout => "Logout",
                    Command::Note(_) => "Note",
                    Command::ClearLogs => "ClearLogs",
                    Command::Shutdown => "Shutdown",
                };
                storage::append_log(&format!(
                    "{} 收到命令：{label}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                ));
            }
            match incoming {
                Incoming::Command(Command::Login {
                    settings,
                    remember_password,
                }) => self.login(settings, remember_password),
                Incoming::Command(Command::Restore) => self.restore(),
                Incoming::Command(Command::LoginSaved) => self.login_saved(),
                Incoming::Command(Command::CheckNow { settings }) => self.check_now(settings),
                Incoming::Command(Command::Tune(tuning)) => self.tune(tuning),
                Incoming::Command(Command::SetServiceAutoStart(auto)) => {
                    self.set_service_auto_start(auto)
                }
                Incoming::Command(Command::Logout) => self.logout(),
                Incoming::Command(Command::Note(text)) => {
                    self.log(text);
                    self.publish();
                }
                Incoming::Command(Command::Shutdown) => {
                    self.log("引擎退出。");
                    self.publish();
                    // 日志是同步写的；端点文件要手动删，`process::exit` 不走 `Drop`。
                    crate::ipc::remove_endpoint();
                    std::process::exit(0);
                }
                Incoming::Command(Command::ClearLogs) => {
                    self.state.logs.clear();
                    self.state.log_sequence += 1;
                    self.publish();
                }
                Incoming::Worker(WorkerEvent::Snapshot {
                    generation,
                    snapshot,
                }) => self.on_snapshot(generation, snapshot),
                Incoming::Worker(WorkerEvent::Round { generation, cause }) => {
                    if generation == self.generation {
                        self.state.checking = true;
                        self.log(cause.label());
                        self.publish();
                    }
                }
                Incoming::Worker(WorkerEvent::Failed { generation, error }) => {
                    if generation == self.generation {
                        self.on_failure(error);
                    }
                }
            }
        }
    }

    fn login(&mut self, mut settings: Settings, remember_password: bool) {
        // 静默丢弃最坑人：界面上点了登录却什么都不发生。
        if self.state.running || self.state.checking {
            let reason = if self.state.running {
                "已经在保活中，这次登录请求被忽略。"
            } else {
                "正在检查网络，请稍后再试。"
            };
            self.state.login_error = Some(reason.to_owned());
            self.log(reason);
            self.publish();
            return;
        }
        self.state.login_error = None;
        // 服务里已存密码时，界面可以留空：沿用存好的那份。
        if settings.password.is_empty()
            && let Ok(Some(stored)) = storage::load_password()
        {
            settings.password = stored;
        }
        if settings.password.is_empty() {
            self.state.login_error = Some("请输入校园网密码。".to_owned());
            self.publish();
            return;
        }
        if remember_password {
            if let Err(error) = storage::save_password(&settings.password) {
                self.state.login_error = Some(error.to_string());
                self.log(error.to_string());
                self.publish();
                return;
            }
        } else if let Err(error) = storage::delete_password() {
            self.state.login_error = Some(error.to_string());
            self.log(error.to_string());
            self.publish();
            return;
        }
        self.remember_password = remember_password;
        self.state.has_password = remember_password;
        self.settings = Some(settings.clone());
        if !self.persist(true) {
            // 设置没保存成功时不要留下新密码。
            if remember_password {
                let _ = storage::delete_password();
            }
            self.state.login_error = Some("保活设置未能保存。".to_owned());
            self.publish();
            return;
        }
        let note = format!(
            "开始登录，检查间隔 {} 分钟。",
            settings.interval.as_secs_f64() / 60.0
        );
        self.begin(settings, true, &note);
    }

    /// 上次没注销就接着保活；没有可用密码时退回登录卡片。
    fn restore(&mut self) {
        let saved = match storage::load_settings() {
            Ok(Some(saved)) => saved,
            Ok(None) => return,
            Err(error) => {
                self.log(error.to_string());
                self.publish();
                return;
            }
        };
        if !saved.keepalive_enabled {
            storage::append_startup("上次是注销状态，不恢复保活");
            return;
        }
        let password = if saved.remember_password {
            storage::load_password().ok().flatten().unwrap_or_default()
        } else {
            String::new()
        };
        self.state.has_password = !password.is_empty();
        if saved.username.is_empty() || password.is_empty() {
            storage::append_startup("未恢复保活：账号或密码不完整");
            self.state.login_error =
                Some("上次退出时没有保存密码，需要重新登录才能恢复保活。".to_owned());
            self.log("上次退出时没有保存密码，需要重新登录才能恢复保活。".to_owned());
            self.publish();
            return;
        }
        storage::append_startup("已恢复保活");
        self.remember_password = saved.remember_password;
        let settings = settings_from(&saved, password);
        let note = format!(
            "接着上次的保活，检查间隔 {} 分钟。",
            settings.interval.as_secs_f64() / 60.0
        );
        self.settings = Some(settings.clone());
        self.begin(settings, true, &note);
    }

    /// 托盘“登录”：用磁盘里的账号密码直接开始保活。
    fn login_saved(&mut self) {
        if self.state.running || self.state.checking {
            let reason = if self.state.running {
                "已经在保活中，这次登录请求被忽略。"
            } else {
                "正在检查网络，请稍后再试。"
            };
            self.state.login_error = Some(reason.to_owned());
            self.log(reason);
            self.publish();
            return;
        }
        let settings = match self.settings_from_storage() {
            Some(settings) => settings,
            None => {
                self.state.login_error = Some("没有可用的账号密码，请打开主界面登录。".to_owned());
                self.log("没有可用的账号密码，请打开主界面登录。".to_owned());
                self.publish();
                return;
            }
        };
        self.state.has_password = true;
        self.settings = Some(settings.clone());
        if !self.persist(true) {
            return;
        }
        let note = format!(
            "用已保存的账号开始保活，检查间隔 {} 分钟。",
            settings.interval.as_secs_f64() / 60.0
        );
        self.begin(settings, true, &note);
    }

    fn check_now(&mut self, settings: Option<Settings>) {
        if self.state.running {
            if let Some(signal) = &self.check_signal {
                signal.store(true, Ordering::Relaxed);
                self.log("已请求立即检查：这一轮结束后立刻开始。".to_owned());
                self.publish();
            }
            return;
        }
        if self.state.checking {
            return;
        }
        let settings = match settings.or_else(|| self.settings.clone()) {
            Some(settings) => settings,
            None => match self.settings_from_storage() {
                Some(settings) => settings,
                None => {
                    self.state.login_error = Some("没有可用的账号密码，无法检查。".to_owned());
                    self.publish();
                    return;
                }
            },
        };
        self.state.checking = true;
        self.log("开始立即检查。".to_owned());
        self.publish();
        self.begin(settings, false, "");
    }

    /// 一次性检查用：没有内存里的设置时从磁盘拼一份出来。
    fn settings_from_storage(&mut self) -> Option<Settings> {
        let saved = storage::load_settings().ok().flatten()?;
        let password = storage::load_password().ok().flatten()?;
        self.remember_password = saved.remember_password;
        self.state.has_password = !password.is_empty();
        Some(settings_from(&saved, password))
    }

    fn begin(&mut self, settings: Settings, repeat: bool, start_note: &str) {
        let _ = crate::events::take_wake();
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        let check_signal = Arc::new(AtomicBool::new(false));
        self.stop = Some(stop.clone());
        self.check_signal = Some(check_signal.clone());
        self.state.running = repeat;
        self.state.checking = true;
        self.state.login_error = None;
        self.state.mode = settings.mode;
        self.state.interval_minutes = settings.interval.as_secs_f64() / 60.0;
        if repeat {
            self.log(start_note.to_owned());
        }
        self.publish();
        let commands = self.commands.clone();
        std::thread::spawn(move || {
            run_checks(settings, repeat, generation, stop, check_signal, commands)
        });
    }

    fn on_snapshot(&mut self, generation: u64, snapshot: CheckSnapshot) {
        if generation != self.generation {
            return;
        }
        self.state.checking = false;
        self.state.internet = snapshot.internet_state;
        self.state.last_check = Some(Local::now().format("%H:%M:%S").to_string());
        if snapshot.result.state != CheckState::Online || cfg!(feature = "http-dump") {
            for line in &snapshot.trace {
                self.log(line.clone());
            }
        }
        let needs_attention = snapshot.result.state == CheckState::NeedsAttention;
        let result = snapshot.result;
        self.log(format!("{}：{}", result.state.label(), result.message));
        self.state.last_result = Some(result);
        if needs_attention {
            self.end_session("账号需要人工处理，已暂停自动重试。".to_owned());
            self.persist(false);
        } else if self.state.running {
            self.log(format!(
                "下次检查：{} 分钟后（系统唤醒或网络变化会提前检查）。",
                self.interval_minutes()
            ));
        }
        self.publish();
    }

    fn on_failure(&mut self, error: String) {
        self.state.checking = false;
        self.log(format!("本轮检查失败：{error}"));
        self.end_session(format!("保活已停止：{error}"));
        self.persist(false);
        self.publish();
    }

    /// 改保活参数。检查线程手里是开工时的设置副本，所以运行中改完要重开一轮。
    fn tune(&mut self, tuning: Tuning) {
        let Some(settings) = &mut self.settings else {
            self.state.login_error =
                Some("还没有登录过：保活参数会随下次登录一起保存。".to_owned());
            self.publish();
            return;
        };
        settings.mode = tuning.mode;
        settings.interval = tuning.interval;
        settings.retry_limit = tuning.retry_limit;
        settings.cooldown = tuning.cooldown;
        self.log(format!(
            "保活参数已更新：{}，间隔 {} 分钟，连续失败 {} 次后冷却 {} 分钟。",
            tuning.mode.label(),
            tuning.interval.as_secs_f64() / 60.0,
            tuning.retry_limit,
            tuning.cooldown.as_secs_f64() / 60.0
        ));
        let running = self.state.running;
        self.persist(running);
        if running {
            if let Some(stop) = &self.stop {
                stop.store(true, Ordering::Relaxed);
            }
            let note = format!(
                "按新参数重开一轮检查，间隔 {} 分钟。",
                tuning.interval.as_secs_f64() / 60.0
            );
            let settings = self.settings.clone().expect("刚刚确认过有设置");
            self.begin(settings, true, &note);
        } else {
            self.publish();
        }
    }

    /// 改“服务随系统启动”。引擎以 SYSTEM 运行，改自己的服务配置不需要提权，
    /// 所以界面上这个开关不必弹 UAC。
    fn set_service_auto_start(&mut self, auto: bool) {
        match crate::service::set_auto_start(auto) {
            Ok(()) => self.log(if auto {
                "后台服务已设为随系统启动：开机就会自动保活。".to_owned()
            } else {
                "后台服务已设为手动启动：开机不再自动保活。".to_owned()
            }),
            Err(error) => self.log(format!("修改服务启动方式失败：{error}")),
        }
        self.publish();
    }

    fn end_session(&mut self, reason: String) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Relaxed);
        }
        self.state.running = false;
        self.state.login_error = Some(reason.clone());
        self.log(reason);
    }

    fn logout(&mut self) {
        if !self.state.running && !self.state.checking {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Relaxed);
        }
        self.state.running = false;
        self.state.checking = false;
        self.state.login_error = None;
        if !self.persist(false) {
            self.log("暂停状态未能写入设置；下次自动启动可能仍会尝试保活。".to_owned());
        }
        self.log("已注销：只停止保活，不会让账号从校园网下线。".to_owned());
        self.publish();
    }

    fn persist(&mut self, keepalive_enabled: bool) -> bool {
        let Some(settings) = &self.settings else {
            return false;
        };
        let saved = SavedSettings {
            username: settings.username.clone(),
            interval_minutes: settings.interval.as_secs_f64() / 60.0,
            mode: settings.mode,
            remember_password: self.remember_password,
            keepalive_enabled,
            retry_limit: settings.retry_limit,
            cooldown_minutes: settings.cooldown.as_secs_f64() / 60.0,
        };
        match storage::save_settings(&saved) {
            Ok(()) => true,
            Err(error) => {
                self.log(error.to_string());
                false
            }
        }
    }

    fn interval_minutes(&self) -> f64 {
        self.settings
            .as_ref()
            .map_or(0.0, |settings| settings.interval.as_secs_f64() / 60.0)
    }

    fn log(&mut self, message: impl Into<String>) {
        let mut text = message.into();
        if text.len() > LOG_LINE_BYTES {
            let cut = (LOG_LINE_BYTES..text.len())
                .find(|index| text.is_char_boundary(*index))
                .unwrap_or(text.len());
            let dropped = text.len() - cut;
            text.truncate(cut);
            text.push_str(&format!("……（已截断 {dropped} 字节）"));
        }
        if self.state.logs.len() == LOG_LINES {
            self.state.logs.remove(0);
        }
        let entry = LogEntry::new(text);
        storage::append_log(&format!("{} {}", entry.at, entry.text));
        self.state.logs.push(entry);
        self.state.log_sequence += 1;
    }

    fn publish(&self) {
        let _ = self.changes.try_send(Arc::new(self.state.clone()));
    }
}

fn settings_from(saved: &SavedSettings, password: String) -> Settings {
    Settings {
        username: saved.username.clone(),
        password,
        interval: Duration::from_secs_f64(saved.interval_minutes * 60.0),
        mode: saved.mode,
        retry_limit: saved.retry_limit,
        cooldown: Duration::from_secs_f64(saved.cooldown_minutes * 60.0),
    }
}

/// 检查线程：一轮检查 + 等待，`repeat` 为假时只跑一轮。
fn run_checks(
    settings: Settings,
    repeat: bool,
    generation: u64,
    stop: Arc<AtomicBool>,
    check_signal: Arc<AtomicBool>,
    commands: Sender<Incoming>,
) {
    let mut backoff = PortalBackoff::new();
    let mut wait_for_network = false;
    loop {
        let order = backoff.order();
        match check_once(&settings, true, &stop, &order, wait_for_network) {
            Ok(snapshot) => {
                backoff.record(&snapshot.attempts, settings.retry_limit, settings.cooldown);
                let _ = commands.try_send(Incoming::Worker(WorkerEvent::Snapshot {
                    generation,
                    snapshot,
                }));
            }
            Err(error) => {
                if !stop.load(Ordering::Relaxed) {
                    let _ = commands.try_send(Incoming::Worker(WorkerEvent::Failed {
                        generation,
                        error: error.to_string(),
                    }));
                }
                return;
            }
        }
        if !repeat {
            return;
        }
        match wait_for_next_check(settings.interval, &stop, &check_signal) {
            None => return,
            Some(cause) => {
                if cause == WakeCause::Manual {
                    backoff.clear_cooldown();
                }
                wait_for_network = matches!(cause, WakeCause::Event(_));
                let _ =
                    commands.try_send(Incoming::Worker(WorkerEvent::Round { generation, cause }));
            }
        }
    }
}

/// 记住上次登录成功的网关，并对连续失败的网关做冷却。
struct PortalBackoff {
    preferred: Portal,
    failures: [u32; 2],
    until: [Option<Instant>; 2],
}

impl PortalBackoff {
    fn new() -> Self {
        Self {
            preferred: Portal::Teaching,
            failures: [0; 2],
            until: [None; 2],
        }
    }

    /// 该按什么顺序尝试网关；两个都在冷却时清空冷却各试一次。
    fn order(&mut self) -> Vec<Portal> {
        let now = Instant::now();
        let ready: Vec<Portal> = Portal::ALL
            .into_iter()
            .filter(|portal| self.until[portal.index()].is_none_or(|until| until <= now))
            .collect();
        if ready.is_empty() {
            self.clear_cooldown();
            return Portal::ALL.to_vec();
        }
        let (first, rest): (Vec<Portal>, Vec<Portal>) = ready
            .into_iter()
            .partition(|portal| *portal == self.preferred);
        first.into_iter().chain(rest).collect()
    }

    fn record(&mut self, attempts: &[LoginAttempt], retry_limit: u32, cooldown: Duration) {
        for attempt in attempts {
            let index = attempt.portal.index();
            if attempt.ok {
                self.preferred = attempt.portal;
                self.failures[index] = 0;
                self.until[index] = None;
            } else {
                self.failures[index] += 1;
                if self.failures[index] >= retry_limit {
                    self.until[index] = Some(Instant::now() + cooldown);
                }
            }
        }
    }

    fn clear_cooldown(&mut self) {
        self.until = [None; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_state(session: &Session) -> State {
        session
            .changes
            .recv_blocking()
            .map(|state| (*state).clone())
            .expect("会话应当发布状态")
    }

    #[test]
    fn notes_append_and_clear() {
        let session = Session::start();
        let first = next_state(&session);
        assert_eq!(first.logs.len(), 1, "启动时只有一条欢迎日志");

        session.note("测试一条");
        let second = next_state(&session);
        assert_eq!(second.logs.last().unwrap().text, "测试一条");
        assert!(second.log_sequence > first.log_sequence);

        session.clear_logs();
        let third = next_state(&session);
        assert!(third.logs.is_empty());
        assert!(third.log_sequence > second.log_sequence);
    }
}
