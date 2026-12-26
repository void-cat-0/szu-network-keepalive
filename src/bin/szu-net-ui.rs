#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 界面进程：托盘 + 按需窗口；所有状态来自后台服务。
//!
//! # 一条硬规则：事件处理器里不做会“泵消息”的调用
//!
//! gpui 分发输入事件时会把 App 借出去（`handle.update(&mut cx, …)`）。而
//! `ShellExecuteW("runas")`、`MessageBoxW`、`IFileDialog::Show` 这类调用弹模态框时，
//! 会在**当前线程**上跑一个嵌套消息循环：队列里的前台任务就地执行，那些任务里的
//! `this.update(cx, …)` 第二次借用 App，直接 panic（`RefCell already borrowed`），
//! 进程随之退出。因为只有恰好有任务到期才重入，看起来还是概率性的。
//!
//! 所以：需要这类能力时一律“登记意图 + 异步执行”——`cx.spawn` 里**先让出一帧**
//! （`background_executor().timer(…).await`）再碰实体，或整个交给后台线程、引擎去做。
//! 提权操作尤其如此：现在界面里根本不提权，起停服务和改启动方式分别走 SCM 与引擎。
//! `tools/check-ui-thread.sh` 会在构建前扫一遍这些 API。

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::{Assets, IconName};
use gpui_kit::component::Icon;
use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, Sizable, StyledExt,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    form::Field,
    h_flex,
    input::{Input, InputContentType, InputState},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit::*;

use szu_network_keepalive::ipc::Client;
use szu_network_keepalive::service::ServiceState;
use szu_network_keepalive::session::{Command, State};
use szu_network_keepalive::tray::{Connection, TrayAction, TrayRuntime};
use szu_network_keepalive::{CheckState, Mode, Settings};

pub struct Dashboard {
    /// 与引擎的连接；服务没起来时为空，界面仍要能打开（至少能去装服务）。
    client: Option<Client>,
    state: Arc<State>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    interval: Entity<InputState>,
    retry_limit: Entity<InputState>,
    cooldown: Entity<InputState>,
    mode: Mode,
    advanced_open: bool,
    /// 输入框校验出来的错误；会话的错误在 `state.login_error` 里。
    input_error: Option<String>,
    /// 界面与引擎版本不一致时的提示。
    version_warning: Option<String>,
    /// 本机后台服务的状态（打开窗口时刷新）。
    service_state: szu_network_keepalive::service::ServiceState,
    /// 运行面板里的设置区是否展开。
    settings_open: bool,
    /// 「停止服务」是否在等第二次点击确认。
    confirm_stop: bool,
    /// 是否有一个服务操作正在进行（等 UAC / 等状态变化）。
    service_pending: bool,
    /// 是否已经收到过第一份状态（只用于日志）。
    seen_state: bool,
    /// 状态接收任务是否已经挂在这条连接上。
    attached: bool,
    /// 服务是否随系统自动启动（开机保活）。
    service_auto: bool,
    toast: Option<String>,
    /// 日志滚动区的句柄。存在实体上而不是窗口里：句柄要和 `.track_scroll` 用的是同一个，
    /// 而 `Scrollable` 自己会按元素 id 另外建一个窗口级的句柄。
    log_scroll: ScrollHandle,
    /// 有新日志时要不要跟到底部。
    stick_logs: bool,
    remember_credentials: bool,
    autostart_enabled: bool,
    window_handle: Option<AnyWindowHandle>,
    tray: Option<TrayRuntime>,
}

impl Dashboard {
    fn new(window: &mut Window, client: Option<Client>, cx: &mut Context<Self>) -> Self {
        // 界面只从磁盘读一次，用来预填输入框；设置与会话状态归 session 管。
        let mut startup_notes = Vec::new();
        let saved = match szu_network_keepalive::storage::load_settings() {
            Ok(Some(saved)) => saved,
            Ok(None) => szu_network_keepalive::storage::SavedSettings::default(),
            Err(error) => {
                startup_notes.push(error.to_string());
                szu_network_keepalive::storage::SavedSettings::default()
            }
        };
        let password_value = if saved.remember_password {
            match szu_network_keepalive::storage::load_user_password() {
                Ok(Some(password)) => password,
                Ok(None) => {
                    startup_notes.push("系统凭据库中没有找到已保存的密码，请重新输入。".to_owned());
                    String::new()
                }
                Err(error) => {
                    startup_notes.push(error.to_string());
                    String::new()
                }
            }
        } else {
            String::new()
        };
        let username = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.username.clone())
                .placeholder("输入校园网账号")
                .clean_on_escape()
        });
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .default_value(password_value)
                .placeholder("输入校园网密码")
        });
        let interval = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.interval_minutes.to_string())
                .placeholder("检查间隔（分钟）")
        });
        let retry_limit = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.retry_limit.to_string())
                .placeholder("连续失败次数")
        });
        let cooldown = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.cooldown_minutes.to_string())
                .placeholder("冷却时间（分钟）")
        });

        let mut dashboard = Self {
            client,
            state: Arc::new(State::default()),
            username,
            password,
            interval,
            retry_limit,
            cooldown,
            mode: saved.mode,
            advanced_open: true,
            input_error: None,
            version_warning: None,
            service_state: szu_network_keepalive::service::status(),
            settings_open: false,
            confirm_stop: false,
            service_pending: false,
            seen_state: false,
            attached: false,
            service_auto: szu_network_keepalive::service::auto_start(),
            toast: None,
            log_scroll: ScrollHandle::default(),
            stick_logs: true,
            remember_credentials: saved.remember_password,
            autostart_enabled: {
                // 旧版本登记的是别的路径：按原意图改写到当前 exe。
                if szu_network_keepalive::startup::heal_path() {
                    startup_notes.push("开机自启动项原先指向旧位置，已更新为当前程序。".to_owned());
                }
                szu_network_keepalive::startup::is_enabled()
            },
            window_handle: None,
            tray: None,
        };
        match TrayRuntime::new() {
            Ok(tray) => {
                // 菜单是“建成即固定”的，只有我们主动摆才变；先按当前状态摆一次，
                // 否则登录/注销两项会一直是创建时的灰底。
                tray.update(&dashboard.state, dashboard.connection());
                dashboard.tray = Some(tray);
            }
            Err(error) => dashboard.note(format!("系统托盘不可用：{error}")),
        }
        for note in startup_notes {
            dashboard.note(note);
        }
        dashboard
    }

    /// 连上引擎并开始收状态；连不上返回 false。
    ///
    /// 启动时 `wait_for_service()` 可能已经把连接建好了，那种情况下不能直接返回——
    /// 连接存在但没人收状态，界面就会一直停在默认状态（看起来像“保活已经在跑，
    /// 界面却还在登录页”）。所以这里优先接管已有的连接。
    fn connect(&mut self, cx: &mut Context<Self>) -> bool {
        if self.attached {
            return false;
        }
        let Some(client) = self.client.take().or_else(|| Client::connect().ok()) else {
            return false;
        };
        let changes = client.states.clone();
        self.client = Some(client);
        self.attached = true;
        if self.input_error.as_deref() == Some("后台服务已断开。") {
            self.input_error = None;
        }
        cx.spawn(async move |this, cx| {
            // 让出一拍再开始：调用点即使还在构造实体，也不会和它的租约打架。
            cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
            while let Ok(state) = changes.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.apply_state(state);
                    cx.notify();
                });
            }
            // 引擎退出或掉线：界面留着，提示去处理服务。
            let _ = this.update(cx, |this, cx| {
                this.client = None;
                this.attached = false;
                this.state = Arc::new(State::default());
                this.input_error = Some("后台服务已断开。".to_owned());
                this.sync_tray();
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 窗口每次重开都会换一个 Window，输入框状态里的焦点与窗口订阅都绑在旧窗口上，
    /// 所以重建输入框并沿用当前文本。
    fn rebind_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.service_state = szu_network_keepalive::service::status();
        self.service_auto = szu_network_keepalive::service::auto_start();
        let username = self.username.read(cx).value().to_string();
        let password = self.password.read(cx).value().to_string();
        let interval = self.interval.read(cx).value().to_string();
        let retry_limit = self.retry_limit.read(cx).value().to_string();
        let cooldown = self.cooldown.read(cx).value().to_string();
        self.username = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(username)
                .placeholder("输入校园网账号")
                .clean_on_escape()
        });
        self.password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .default_value(password)
                .placeholder("输入校园网密码")
        });
        self.interval = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(interval)
                .placeholder("检查间隔（分钟）")
        });
        self.retry_limit = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(retry_limit)
                .placeholder("连续失败次数")
        });
        self.cooldown = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(cooldown)
                .placeholder("冷却时间（分钟）")
        });
    }

    /// 三个数值项：间隔、连续失败次数、冷却。校验失败时写上错误并返回 None。
    fn numbers_from_inputs(&mut self, cx: &App) -> Option<(Duration, u32, Duration)> {
        let minutes = self
            .interval
            .read(cx)
            .value()
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|minutes| (0.5..=1440.0).contains(minutes));
        let Some(minutes) = minutes else {
            self.input_error = Some("检查间隔需在 0.5～1440 分钟之间".to_owned());
            return None;
        };
        let retry_limit = self
            .retry_limit
            .read(cx)
            .value()
            .to_string()
            .parse::<u32>()
            .ok()
            .filter(|limit| (3..=10).contains(limit));
        let Some(retry_limit) = retry_limit else {
            self.input_error = Some("连续失败次数需在 3～10 之间".to_owned());
            return None;
        };
        let cooldown_minutes = self
            .cooldown
            .read(cx)
            .value()
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|minutes| (10.0..=60.0).contains(minutes));
        let Some(cooldown_minutes) = cooldown_minutes else {
            self.input_error = Some("冷却时间需在 10～60 分钟之间".to_owned());
            return None;
        };
        Some((
            Duration::from_secs_f64(minutes * 60.0),
            retry_limit,
            Duration::from_secs_f64(cooldown_minutes * 60.0),
        ))
    }

    /// 提交保活参数：运行中改完立刻让引擎按新参数重开一轮。
    fn apply_tuning(&mut self, cx: &mut Context<Self>) {
        self.input_error = None;
        let Some((interval, retry_limit, cooldown)) = self.numbers_from_inputs(cx) else {
            cx.notify();
            return;
        };
        let Some(client) = &self.client else {
            self.input_error = Some("后台服务没有连接上，修改无法生效。".to_owned());
            cx.notify();
            return;
        };
        let tuning = szu_network_keepalive::session::Tuning {
            mode: self.mode,
            interval,
            retry_limit,
            cooldown,
        };
        match client.send(Command::Tune(tuning)) {
            Ok(()) => self.toast("已应用，正在按新参数重新检查。", cx),
            Err(error) => {
                self.client = None;
                self.attached = false;
                self.input_error = Some(format!("后台服务连接已失效（{error}），正在重连。"));
                cx.notify();
            }
        }
    }

    fn settings_from_inputs(&mut self, cx: &App) -> Option<Settings> {
        let username = self.username.read(cx).value().to_string().trim().to_owned();
        if username.is_empty() {
            self.input_error = Some("请输入校园网账号".to_owned());
            return None;
        }
        let password = self.password.read(cx).value().to_string();
        // 服务里已经存了密码时，这里可以留空，引擎会沿用存好的那份。
        if password.is_empty() && !self.state.has_password {
            self.input_error = Some("请输入校园网密码".to_owned());
            return None;
        }
        let (interval, retry_limit, cooldown) = self.numbers_from_inputs(cx)?;
        Some(Settings {
            username,
            password,
            interval,
            mode: self.mode,
            retry_limit,
            cooldown,
        })
    }

    fn login(&mut self, cx: &mut Context<Self>) {
        szu_network_keepalive::storage::append_startup(&format!(
            "界面：点击登录（已连接={} 保活中={} 检查中={} 服务={}）",
            self.client.is_some(),
            self.state.running,
            self.state.checking,
            self.service_state.label(),
        ));
        if self.busy() {
            self.input_error = Some("正在检查中，请稍候。".to_owned());
            cx.notify();
            return;
        }
        self.input_error = None;
        let Some(settings) = self.settings_from_inputs(cx) else {
            cx.notify();
            return;
        };
        // 界面可能是先于服务启动的，这里再试一次连接。
        if self.client.is_none() {
            self.connect(cx);
        }
        let Some(client) = &self.client else {
            self.input_error = Some(
                "后台服务没有连接上：请确认服务已安装，并在「设置 → 后台保活服务」里启动。"
                    .to_owned(),
            );
            cx.notify();
            return;
        };
        let sent = client.send(Command::Login {
            settings,
            remember_password: self.remember_credentials,
        });
        if let Err(error) = sent {
            // 连接废了（引擎重启过之类）：清掉，交给 watch_for_service 重连。
            self.client = None;
            self.attached = false;
            self.input_error = Some(format!("后台服务连接已失效（{error}），正在重连。"));
        }
        cx.notify();
    }

    /// 服务可能比界面晚起来（比如刚在安装器里装完），后台隔几秒试着连一次。
    fn watch_for_service(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let missing = this
                    .update(cx, |this, _| {
                        this.sync_tray();
                        this.client.is_none()
                    })
                    .unwrap_or(false);
                if missing {
                    let _ = this.update(cx, |this, cx| {
                        this.service_state = szu_network_keepalive::service::status();
                        if this.connect(cx) {
                            this.note("已连接后台服务。");
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn logout(&mut self, cx: &mut Context<Self>) {
        if let Some(client) = &self.client {
            let _ = client.send(Command::Logout);
        }
        cx.notify();
    }

    fn start_one_shot(&mut self, cx: &mut Context<Self>) {
        let settings = if self.running() {
            None
        } else {
            self.settings_from_inputs(cx)
        };
        if let Some(client) = &self.client {
            let _ = client.send(Command::CheckNow { settings });
        }
        cx.notify();
    }

    fn apply_state(&mut self, state: Arc<State>) {
        // 界面到底有没有收到状态，是“点了没反应”这类问题的分水岭，写进启动日志。
        if !self.seen_state {
            self.seen_state = true;
            szu_network_keepalive::storage::append_startup(&format!(
                "界面：收到第一份状态（保活中={} 检查中={} 日志 {} 条）",
                state.running,
                state.checking,
                state.logs.len()
            ));
        }
        if state.running != self.state.running {
            szu_network_keepalive::storage::append_startup(&format!(
                "界面：保活状态 {} → {}",
                self.state.running, state.running
            ));
        }
        // 只有本来就在底部才跟到底：用户滚上去看旧日志时，不该被新日志拽走。
        if state.log_sequence != self.state.log_sequence {
            self.stick_logs = self.following_logs();
        }

        if !state.version.is_empty() && state.version != szu_network_keepalive::VERSION {
            self.version_warning = Some(format!(
                "界面 v{} 与后台引擎 v{} 版本不一致，请安装同一版本。",
                szu_network_keepalive::VERSION,
                state.version
            ));
        }
        self.state = state;
        self.sync_tray();
    }

    /// 日志区是不是还停在底部（或者根本没有超出可视区）。
    fn following_logs(&self) -> bool {
        self.log_scroll.offset().y + self.log_scroll.max_offset().y <= px(1.)
    }

    /// 界面到引擎的连接情况，托盘据此决定说什么。
    fn connection(&self) -> Connection {
        if self.client.is_some() {
            return Connection::Live;
        }
        match self.service_state {
            ServiceState::Running | ServiceState::StartPending => Connection::Reconnecting,
            state => Connection::ServiceDown(state),
        }
    }

    /// 把托盘菜单摆成当前状态。菜单内容没变时 `TrayRuntime::update` 自己会跳过。
    fn sync_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.update(&self.state, self.connection());
        }
    }

    /// 界面显示的错误：输入校验优先，其次会话报的错。
    fn error(&self) -> Option<&str> {
        self.input_error
            .as_deref()
            .or(self.state.login_error.as_deref())
    }

    fn running(&self) -> bool {
        self.state.running
    }

    fn busy(&self) -> bool {
        self.state.running || self.state.checking
    }

    fn toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.toast = Some(message.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.toast.as_deref() == Some(message.as_str()) {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn write_log_file(&mut self, path: &std::path::Path) {
        match std::fs::write(path, self.log_lines().join("\n")) {
            Ok(()) => self.note(format!("日志已导出到 {}", path.display())),
            Err(error) => self.note(format!("导出日志失败：{error}")),
        }
    }

    fn export_logs(&mut self, cx: &mut Context<Self>) {
        let directory = szu_network_keepalive::storage::config_dir();
        let picked = cx.prompt_for_new_path(&directory, Some("szu-keepalive.log"));
        cx.spawn(async move |this, cx| {
            let path = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.note(format!("无法打开保存对话框：{error}"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let _ = this.update(cx, |this, cx| {
                this.write_log_file(&path);
                cx.notify();
            });
        })
        .detach();
    }

    /// 往会话日志里写一条界面自己产生的话；没有引擎时只写 startup.log。
    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        match &self.client {
            Some(client) => {
                let _ = client.send(Command::Note(text));
            }
            None => szu_network_keepalive::storage::append_startup(&text),
        }
    }

    fn log_lines(&self) -> Vec<String> {
        self.state
            .logs
            .iter()
            .map(|entry| format!("{} {}", entry.at, entry.text))
            .collect()
    }

    fn interval_text(&self, cx: &App) -> String {
        let minutes = self.interval.read(cx).value().to_string();
        if minutes.is_empty() {
            "—".to_owned()
        } else {
            minutes
        }
    }

    fn status_text(&self, cx: &mut Context<Self>) -> (&'static str, Hsla) {
        if self.state.checking {
            return ("检查中", cx.theme().info);
        }
        match self.state.last_result.as_ref().map(|result| result.state) {
            Some(state) => {
                let color = match state {
                    CheckState::Online => cx.theme().success,
                    CheckState::Offline => cx.theme().warning,
                    CheckState::NeedsAttention | CheckState::Unreachable => cx.theme().danger,
                };
                (state.label(), color)
            }
            None => ("尚未检查", cx.theme().muted_foreground),
        }
    }

    /// 服务操作分成两类：启停由界面直接做（安装时已把服务的 DACL 放开到
    /// “交互用户可启停”），改启动方式交给引擎（它本身就是 SYSTEM）。
    /// 两条路都不弹 UAC——界面里弹 UAC 会切到安全桌面，GPU 窗口在那之后容易出问题。
    fn service_start_stop(&mut self, stop: bool, cx: &mut Context<Self>) {
        if self.service_pending {
            return;
        }
        self.service_pending = true;
        self.confirm_stop = false;
        let before = (self.service_state, self.service_auto);
        szu_network_keepalive::storage::append_startup(&format!(
            "界面：{}服务（当前 {}）",
            if stop { "停止" } else { "启动" },
            self.service_state.label()
        ));
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if stop {
                        szu_network_keepalive::service::stop_user()
                    } else {
                        szu_network_keepalive::service::start_user()
                    }
                })
                .await;
            if let Err(error) = outcome {
                let _ = this.update(cx, |this, cx| {
                    this.service_pending = false;
                    this.note(error);
                    cx.notify();
                });
                return;
            }
            poll_service_change(this, before, cx).await;
        })
        .detach();
    }

    /// 改「服务随系统启动」：让引擎去改，界面只等结果。
    fn service_set_auto(&mut self, auto: bool, cx: &mut Context<Self>) {
        if self.service_pending {
            return;
        }
        // 改启动方式的是引擎自己（它以 SYSTEM 运行），所以必须先连着它。
        // 服务停着的时候这个开关是灰的，点不到这里。
        let Some(client) = &self.client else {
            self.input_error = Some("后台服务没有连接上，无法修改启动方式。".to_owned());
            cx.notify();
            return;
        };
        if let Err(error) = client.send(Command::SetServiceAutoStart(auto)) {
            self.client = None;
            self.attached = false;
            self.input_error = Some(format!("后台服务连接已失效（{error}），正在重连。"));
            cx.notify();
            return;
        }
        self.service_pending = true;
        let before = (self.service_state, self.service_auto);
        szu_network_keepalive::storage::append_startup(&format!(
            "界面：服务改为{}（当前随系统启动 {}）",
            if auto {
                "随系统启动"
            } else {
                "手动启动"
            },
            self.service_auto
        ));
        cx.spawn(async move |this, cx| {
            poll_service_change(this, before, cx).await;
        })
        .detach();
    }

    /// 服务那一行的动作按钮；没装服务时什么也不显示。
    fn service_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        if !cfg!(target_os = "windows")
            || self.service_state == szu_network_keepalive::service::ServiceState::NotInstalled
        {
            return div().into_any_element();
        }
        let running = matches!(
            self.service_state,
            szu_network_keepalive::service::ServiceState::Running
                | szu_network_keepalive::service::ServiceState::StartPending
        );
        h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("service-toggle")
                    .secondary()
                    .small()
                    .disabled(self.service_pending)
                    .label(match (running, self.confirm_stop) {
                        (false, _) => "启动服务",
                        (true, false) => "停止服务",
                        (true, true) => "确认停止（保活中断）",
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !running {
                            this.service_start_stop(false, cx);
                            return;
                        }
                        // 停止会中断保活，要求再点一次确认；5 秒没点就复位。
                        if !this.confirm_stop {
                            this.confirm_stop = true;
                            this.toast("再点一次确认停止服务：保活会中断。", cx);
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(Duration::from_secs(5)).await;
                                let _ = this.update(cx, |this, cx| {
                                    if this.confirm_stop {
                                        this.confirm_stop = false;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                            return;
                        }
                        this.confirm_stop = false;
                        this.service_start_stop(true, cx);
                    })),
            )
            .child(
                Switch::new("service-auto")
                    .checked(self.service_auto)
                    .disabled(self.service_pending || !running)
                    .label("服务随系统启动")
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.service_set_auto(*enabled, cx);
                    })),
            )
            .into_any_element()
    }

    fn mode_button(&self, id: &'static str, mode: Mode, cx: &mut Context<Self>) -> Button {
        Button::new(id)
            .secondary()
            .small()
            .selected(self.mode == mode)
            .label(mode.label())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.mode = mode;
                cx.notify();
            }))
    }

    fn login_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let error = self.error().map(str::to_owned).map(|error| {
            div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(error)
                .into_any_element()
        });
        let advanced = self.advanced_section(cx);
        let service_hint = self.client.is_none().then(|| {
            div()
                .text_sm()
                .text_color(cx.theme().warning)
                .child(
                    "后台服务未运行：先运行安装包装好服务，再到下方「设置 → 后台保活服务」里启动。",
                )
                .into_any_element()
        });

        v_flex()
            .size_full()
            .items_center()
            .gap_4()
            .p_6()
            .pt(px(48.))
            .overflow_y_scrollbar()
            .children(service_hint)
            .child(
                v_flex()
                    .w(px(420.))
                    .gap_4()
                    .p_6()
                    .rounded(cx.theme().radius_lg)
                    .bg(cx.theme().popover)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xl().font_bold().child("SZU 校园网保活"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("登录校园网账号，保持长期在线。"),
                            ),
                    )
                    .child(
                        Field::new().label("校园网账号").child(
                            Input::new(&self.username)
                                .disabled(self.state.checking)
                                .w_full(),
                        ),
                    )
                    .child(
                        Field::new().label("校园网密码").child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Input::new(&self.password)
                                        .content_type(InputContentType::Password)
                                        .disabled(self.state.checking)
                                        .w_full(),
                                )
                                .children(self.state.has_password.then(|| {
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("服务里已保存密码，留空即沿用。")
                                }))
                                .child(
                                    h_flex().child(
                                        Checkbox::new("remember-credentials")
                                            .checked(self.remember_credentials)
                                            .disabled(self.state.checking)
                                            .label("记住账号密码")
                                            .on_click(cx.listener(
                                                |this, checked: &bool, _, cx| {
                                                    this.remember_credentials = *checked;
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                                ),
                        ),
                    )
                    .children(error)
                    .child(
                        Button::new("login")
                            .primary()
                            .w_full()
                            .label(if self.state.checking {
                                "检查中…"
                            } else {
                                "登录"
                            })
                            .loading(self.state.checking)
                            .on_click(cx.listener(|this, _, _, cx| this.login(cx))),
                    )
                    .child(advanced),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("关闭窗口只是收起界面，托盘图标还在；保活在后台服务里继续。"),
            )
            .into_any_element()
    }

    // ── 设置区：登录卡片与运行面板共用同一套控件 ──────────────────────

    /// 认证区域。
    fn mode_field(&self, cx: &mut Context<Self>) -> AnyElement {
        Field::new()
            .label("认证区域")
            .description("自动：先试上次登录成功的区域，不行再试另一个。")
            .child(h_flex().gap_2().children([
                self.mode_button("mode-auto", Mode::Auto, cx),
                self.mode_button("mode-teaching", Mode::Teaching, cx),
                self.mode_button("mode-dorm", Mode::Dorm, cx),
            ]))
            .into_any_element()
    }

    /// 一个「输入框 + 单位」的数值项。
    fn number_field(
        &self,
        label: &'static str,
        description: &'static str,
        input: &Entity<InputState>,
        unit: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Field::new()
            .label(label)
            .description(description)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Input::new(input).w(px(120.)))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(unit),
                    ),
            )
            .into_any_element()
    }

    /// 保活参数：与账号无关，运行中改也安全。
    fn keepalive_fields(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.mode_field(cx))
            .child(self.number_field(
                "检查间隔",
                "每隔多久确认一次本机是否在线。",
                &self.interval,
                "分钟",
                cx,
            ))
            .child(self.number_field(
                "连续失败次数",
                "同一个区域连续失败这么多次就先放弃它。",
                &self.retry_limit,
                "次",
                cx,
            ))
            .child(self.number_field(
                "失败冷却",
                "放弃后隔多久再试这个区域。",
                &self.cooldown,
                "分钟",
                cx,
            ))
            .into_any_element()
    }

    /// 后台保活服务：状态 + 停止/启动 + 是否随系统启动。
    fn service_field(&self, cx: &mut Context<Self>) -> AnyElement {
        Field::new()
            .label("后台保活服务")
            .description(
                "独立于界面的后台服务，即使界面和托盘关闭也可以继续运行。服务的开机自动连接需要记住密码才会真正生效。",
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.service_state.label()),
                    )
                    .child(self.service_actions(cx)),
            )
            .into_any_element()
    }

    /// 托盘随登录启动（HKCU Run），和服务是两件事。
    fn autostart_field(&self, cx: &mut Context<Self>) -> AnyElement {
        Field::new()
            .label("登录时启动托盘")
            .description("只影响这个托盘图标，和上面的服务无关。")
            .child(
                Switch::new("autostart")
                    .checked(self.autostart_enabled)
                    .disabled(!szu_network_keepalive::startup::supported())
                    .label("随登录启动")
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        match szu_network_keepalive::startup::set_enabled(*enabled) {
                            Ok(()) => {
                                this.autostart_enabled = *enabled;
                                this.note(if *enabled {
                                    "已启用登录时启动。".to_owned()
                                } else {
                                    "已关闭登录时启动。".to_owned()
                                });
                            }
                            Err(error) => this.note(format!("设置开机自启动失败：{error}")),
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn group_title(&self, text: &'static str, cx: &Context<Self>) -> AnyElement {
        div()
            .text_xs()
            .font_bold()
            .text_color(cx.theme().muted_foreground)
            .child(text)
            .into_any_element()
    }

    /// 完整的设置面板。`apply` 为真时（运行中）多一个「应用修改」按钮：
    /// 登录卡片里的值在点「登录」时才提交，运行中则需要显式应用。
    fn settings_section(&self, cx: &mut Context<Self>, apply: bool) -> AnyElement {
        let keepalive = self.keepalive_fields(cx);
        let mut section = v_flex()
            .gap_3()
            .child(self.group_title("保活参数", cx))
            .child(keepalive);
        if apply {
            section = section.child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("apply-settings")
                            .primary()
                            .small()
                            .label("应用修改")
                            .on_click(cx.listener(|this, _, _, cx| this.apply_tuning(cx))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("改完点这里，立刻按新参数重开一轮检查。"),
                    ),
            );
        }
        section
            .child(div().pt_2().border_t_1().border_color(cx.theme().border))
            .child(self.group_title("系统", cx))
            .child(self.service_field(cx))
            .child(self.autostart_field(cx))
            .into_any_element()
    }

    /// 登录卡片里的「设置」（折叠）。
    fn advanced_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let summary = format!(
            "{} · {} 分钟 · 失败 {} 次冷却 {} 分钟 · 托盘自启 {}",
            self.mode.label(),
            self.interval_text(cx),
            self.retry_limit.read(cx).value(),
            self.cooldown.read(cx).value(),
            if self.autostart_enabled { "开" } else { "关" },
        );
        let body = self.advanced_open.then(|| self.settings_section(cx, false));
        v_flex()
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                // 整行都可以点：图标 + 标题就是开关，不再单独放一个按钮。
                h_flex()
                    .id("toggle-advanced")
                    .items_center()
                    .gap_3()
                    .py_1()
                    .cursor_pointer()
                    .child(Icon::new(IconName::Settings).text_color(cx.theme().muted_foreground))
                    .child(div().text_sm().font_bold().child("设置"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(summary),
                    )
                    .child(div().flex_1())
                    .child(
                        Icon::new(if self.advanced_open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .text_color(cx.theme().muted_foreground),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced_open = !this.advanced_open;
                        cx.notify();
                    })),
            )
            .children(body)
            .into_any_element()
    }

    fn info_item(&self, title: &'static str, value: String, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(title),
            )
            .child(div().text_sm().child(value))
            .into_any_element()
    }

    fn run_view(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let scroll = self.log_scroll.clone();
        if std::mem::take(&mut self.stick_logs) {
            scroll.scroll_to_bottom();
        }
        let (status, color) = self.status_text(cx);
        let account = self.username.read(cx).value().to_string();
        let internet = self.state.internet.label();

        v_flex()
            .size_full()
            .min_h_0()
            .gap_5()
            .p_6()
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().size_2().rounded_full().bg(color))
                            .child(div().text_lg().font_bold().child(status)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(account),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("check-now")
                            .secondary()
                            .label("立即检查")
                            .loading(self.state.checking)
                            .disabled(self.state.checking)
                            .on_click(cx.listener(|this, _, _, cx| this.start_one_shot(cx))),
                    )
                    .child(
                        Button::new("logout")
                            .danger()
                            .label("注销")
                            .on_click(cx.listener(|this, _, _, cx| this.logout(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_8()
                    .child(self.info_item("认证区域", self.state.mode.label().to_owned(), cx))
                    .child(self.info_item(
                        "检查间隔",
                        format!("{} 分钟", self.state.interval_minutes),
                        cx,
                    ))
                    .child(self.info_item("外网连接", internet.to_owned(), cx))
                    .child(self.info_item("后台服务", self.service_state.label().to_owned(), cx))
                    .child(
                        self.info_item(
                            "上次检查",
                            self.state
                                .last_check
                                .clone()
                                .unwrap_or_else(|| "—".to_owned()),
                            cx,
                        ),
                    ),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        // 图标 + 「设置」整行就是开关，和登录卡片一致。
                        h_flex()
                            .id("toggle-run-settings")
                            .items_center()
                            .gap_3()
                            .py_1()
                            .cursor_pointer()
                            .child(
                                Icon::new(IconName::Settings)
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(div().text_sm().font_bold().child("设置"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("保活参数改完点「应用修改」即时生效。"),
                            )
                            .child(div().flex_1())
                            .child(
                                Icon::new(if self.settings_open {
                                    IconName::ChevronUp
                                } else {
                                    IconName::ChevronDown
                                })
                                .text_color(cx.theme().muted_foreground),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_open = !this.settings_open;
                                cx.notify();
                            })),
                    )
                    .children(self.settings_open.then(|| {
                        // 和日志一样的卡片：有边框和底色，才看得出里面可以滚。
                        v_flex()
                            .max_h(px(340.))
                            .p_4()
                            .rounded(cx.theme().radius_lg)
                            .bg(cx.theme().popover)
                            .border_1()
                            .border_color(cx.theme().border)
                            .overflow_y_scrollbar()
                            .id("run-settings-scroll")
                            .child(self.settings_section(cx, true))
                    })),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_sm().font_medium().child("运行日志"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("点某一行复制该行"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new("export-logs")
                                            .ghost()
                                            .small()
                                            .label("导出")
                                            .disabled(self.state.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.export_logs(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("copy-logs")
                                            .ghost()
                                            .small()
                                            .label("复制全部")
                                            .disabled(self.state.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let text = this.log_lines().join("\n");
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text,
                                                ));
                                                this.toast("已复制全部日志", cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("clear-logs")
                                            .ghost()
                                            .small()
                                            .label("清空")
                                            .disabled(self.state.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(client) = &this.client {
                                                    let _ = client.send(Command::ClearLogs);
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        // 外层只负责定位：滚动条要盖在滚动区上面，不能跟着内容一起滚。
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .p_4()
                                    .size_full()
                                    .rounded(cx.theme().radius_lg)
                                    .bg(cx.theme().popover)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .id("log-scroll")
                                    // 句柄必须由 `.track_scroll` 交给这个元素，
                                    // 滚到底才是对这个滚动区说的。
                                    .track_scroll(&scroll)
                                    .overflow_y_scroll()
                                    .children(self.state.logs.iter().enumerate().map(
                                        |(index, entry)| {
                                            let line = format!("{} {}", entry.at, entry.text);
                                            h_flex()
                                                .id(ElementId::NamedInteger(
                                                    SharedString::new_static("log-row"),
                                                    index as u64,
                                                ))
                                                .items_start()
                                                .gap_3()
                                                .px_2()
                                                .py_1()
                                                .rounded(cx.theme().radius)
                                                .cursor_pointer()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(entry.at.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .child(entry.text.clone()),
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(line.clone()),
                                                    );
                                                    this.toast("已复制这一行日志", cx);
                                                }))
                                        },
                                    )),
                            )
                            // 滚动条读的也是这个句柄，跟着同一个 offset 走。
                            .vertical_scrollbar(&scroll),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "关闭窗口只是收起界面，可从托盘菜单重新打开；保活继续在后台服务里运行。",
                    ),
            )
            .into_any_element()
    }
}

impl Render for Dashboard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = self.version_warning.clone().map(|warning| {
            h_flex()
                .w_full()
                .px_6()
                .py_2()
                .bg(cx.theme().danger)
                .text_color(cx.theme().danger_foreground)
                .text_sm()
                .child(warning)
                .into_any_element()
        });
        let content = if self.running() {
            self.run_view(window, cx)
        } else {
            self.login_view(cx)
        };

        let toast = self.toast.clone().map(|message| {
            h_flex()
                .absolute()
                .bottom(px(24.))
                .left_0()
                .right_0()
                .justify_center()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_2()
                        .rounded_full()
                        .bg(cx.theme().primary)
                        .text_color(cx.theme().primary_foreground)
                        .text_sm()
                        .font_medium()
                        .child(Icon::new(IconName::CircleCheck).small())
                        .child(message),
                )
                .into_any_element()
        });

        v_flex()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .children(warning)
            .child(content)
            .children(toast)
    }
}

fn window_options(cx: &mut App, show: bool) -> WindowOptions {
    WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::new(format!(
                "SZU 校园网保活 v{}",
                szu_network_keepalive::VERSION
            ))),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(820.)), cx)),
        show,
        ..Default::default()
    }
}

fn open_dashboard_window(
    dashboard: &Entity<Dashboard>,
    cx: &mut App,
) -> Result<AnyWindowHandle, String> {
    let (handle, _) = gpui_kit::open_window(window_options(cx, true), cx, |window, cx| {
        dashboard.update(cx, |dashboard, cx| dashboard.rebind_inputs(window, cx));
        dashboard.clone()
    })
    .map_err(|error| error.to_string())?;
    Ok(handle)
}

fn show_window(dashboard: &Entity<Dashboard>, cx: &mut AsyncApp) {
    if let Some(handle) = dashboard.read_with(cx, |dashboard, _| dashboard.window_handle)
        && handle
            .update(cx, |_, window, app| {
                app.activate(true);
                window.activate_window();
            })
            .is_ok()
    {
        return;
    }
    match cx.update(|cx| open_dashboard_window(dashboard, cx)) {
        Ok(handle) => dashboard.update(cx, |dashboard, _| dashboard.window_handle = Some(handle)),
        Err(error) => dashboard.update(cx, |dashboard, _| {
            dashboard.note(format!("无法打开主界面：{error}"));
        }),
    }
}

/// 另一个界面实例启动时会留一个 show.request，每秒看一次。
fn spawn_show_requests(dashboard: Entity<Dashboard>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(1000))
                .await;
            if szu_network_keepalive::instance::take_show_request() {
                show_window(&dashboard, cx);
            }
        }
    })
    .detach();
}

fn spawn_tray_loop(dashboard: Entity<Dashboard>, cx: &mut App) {
    let Some(receiver) = dashboard.read(cx).tray.as_ref().map(TrayRuntime::receiver) else {
        return;
    };
    cx.spawn(async move |cx| {
        while let Ok(action) = receiver.recv().await {
            match action {
                TrayAction::Show => show_window(&dashboard, cx),
                TrayAction::Login => dashboard.update(cx, |dashboard, _| {
                    if let Some(client) = &dashboard.client {
                        let _ = client.send(Command::LoginSaved);
                    }
                }),
                TrayAction::Logout => dashboard.update(cx, |dashboard, _| {
                    if let Some(client) = &dashboard.client {
                        let _ = client.send(Command::Logout);
                    }
                }),
                TrayAction::Check => dashboard.update(cx, |dashboard, _| {
                    if let Some(client) = &dashboard.client {
                        let _ = client.send(Command::CheckNow { settings: None });
                    }
                }),
                TrayAction::Quit => {
                    // 引擎是系统服务，退出托盘不影响保活。
                    cx.update(|cx| cx.quit());
                    break;
                }
            }
        }
    })
    .detach();
}

/// 等服务的状态与自己记录的不一样，最多约 16 秒。
///
/// 状态查询走后台执行器：`QueryServiceStatusEx` 是普通用户就能做的，不需要提权。
async fn poll_service_change(
    this: WeakEntity<Dashboard>,
    before: (szu_network_keepalive::service::ServiceState, bool),
    cx: &mut AsyncApp,
) {
    for _ in 0..40 {
        cx.background_executor()
            .timer(Duration::from_millis(400))
            .await;
        let after = cx
            .background_executor()
            .spawn(async {
                (
                    szu_network_keepalive::service::status(),
                    szu_network_keepalive::service::auto_start(),
                )
            })
            .await;
        let changed = after != before;
        let _ = this.update(cx, |this, cx| {
            this.service_state = after.0;
            this.service_auto = after.1;
            // 刚把服务拉起来：界面自己重连，否则得重启界面。
            if this.client.is_none()
                && after.0 == szu_network_keepalive::service::ServiceState::Running
            {
                this.connect(cx);
            }
            cx.notify();
        });
        if changed {
            break;
        }
    }
    let _ = this.update(cx, |this, cx| {
        let changed = (this.service_state, this.service_auto) != before;
        szu_network_keepalive::storage::append_startup(&format!(
            "界面：服务操作结束（{} → {}，随系统启动 {}）",
            if changed { "有变化" } else { "无变化" },
            this.service_state.label(),
            this.service_auto
        ));
        if !changed {
            this.note("没有检测到变化：服务可能没有响应，稍后再试一次。");
        }
        this.service_pending = false;
        cx.notify();
    });
}

/// 等服务起来（服务可能正在启动），最多 3 秒；连不上就让界面以“未连接”状态打开。
fn wait_for_service() -> Option<Client> {
    for _ in 0..30 {
        if let Ok(client) = Client::connect() {
            return Some(client);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn run_ui(started_hidden: bool) {
    use szu_network_keepalive::storage::append_startup;

    szu_network_keepalive::storage::install_panic_hook();

    let Some(_ui) = szu_network_keepalive::instance::acquire_ui() else {
        // 已经开着一个界面。登录自启时那两份 Run 项会同时拉起，别再弹一次窗。
        if !started_hidden {
            szu_network_keepalive::instance::request_show();
        }
        return;
    };
    let client = wait_for_service();
    if client.is_none() {
        append_startup("界面启动：后台服务未运行");
    }
    append_startup(if started_hidden {
        "启动：--autostart（托盘）"
    } else {
        "启动：界面"
    });

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (window_handle, dashboard) =
                gpui_kit::open_window(window_options(cx, !started_hidden), cx, |window, cx| {
                    cx.new(|cx| Dashboard::new(window, client, cx))
                })
                .expect("Failed to open SZU Keepalive window");
            // 连接与收状态都放到实体构造完成之后：在 `cx.new` 里就 spawn 接收任务，
            // 第一帧会撞上实体自己的构造租约，更新被丢掉，界面就一直停在默认状态。
            dashboard.update(cx, |dashboard, cx| {
                dashboard.window_handle = Some(window_handle);
                dashboard.connect(cx);
                dashboard.watch_for_service(cx);
            });

            let has_tray = dashboard.read(cx).tray.is_some();
            if has_tray {
                spawn_tray_loop(dashboard.clone(), cx);
                spawn_show_requests(dashboard.clone(), cx);
            } else {
                cx.set_quit_mode(QuitMode::LastWindowClosed);
            }
            if started_hidden && has_tray {
                let _ = window_handle.update(cx, |_, window, _| window.remove_window());
                dashboard.update(cx, |dashboard, _| dashboard.window_handle = None);
            }
        });
}

fn main() {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let flag = |name: &str| arguments.iter().any(|argument| argument == name);
    run_ui(flag("--tray") || flag("--autostart"));
}
