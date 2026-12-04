#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::Assets;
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

use chrono::Local;

use szu_network_keepalive::tray::{TrayAction, TrayRuntime};
use szu_network_keepalive::{CheckResult, CheckSnapshot, LoginAttempt, Mode, Settings, check_once};

struct LogEntry {
    at: String,
    text: String,
}

impl LogEntry {
    fn new(text: impl Into<String>) -> Self {
        Self {
            at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            text: text.into(),
        }
    }
}

/// 记住上次登录成功的区域，并对连续失败的网关做冷却。
struct PortalBackoff {
    preferred: usize,
    failures: [u32; 2],
    until: [Option<Instant>; 2],
}

const PORTALS: [&str; 2] = ["teaching", "dorm"];

impl PortalBackoff {
    fn new() -> Self {
        Self {
            preferred: 0,
            failures: [0; 2],
            until: [None; 2],
        }
    }

    fn order(&mut self) -> Vec<&'static str> {
        let now = Instant::now();
        let mut order = Vec::new();
        for index in [self.preferred, 1 - self.preferred] {
            if self.until[index].is_none_or(|until| until <= now) {
                order.push(PORTALS[index]);
            }
        }
        if order.is_empty() {
            // 两个网关都在冷却（例如中途换了区域）：清空冷却重新各试一次，
            // 否则会一直等到冷却结束才恢复保活。
            self.until = [None; 2];
            order = PORTALS.to_vec();
        }
        order
    }

    fn record(&mut self, attempts: &[LoginAttempt], retry_limit: u32, cooldown: Duration) {
        for attempt in attempts {
            let index = if attempt.portal == "teaching" { 0 } else { 1 };
            if attempt.ok {
                self.preferred = index;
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
}

pub struct Dashboard {
    username: Entity<InputState>,
    password: Entity<InputState>,
    interval: Entity<InputState>,
    retry_limit: Entity<InputState>,
    cooldown: Entity<InputState>,
    backoff: PortalBackoff,
    mode: Mode,
    logged_in: bool,
    advanced_open: bool,
    login_error: Option<String>,
    running: bool,
    checking: bool,
    last_result: Option<CheckResult>,
    last_check: Option<String>,
    internet_state: String,
    logs: Vec<LogEntry>,
    stick_logs: bool,
    generation: u64,
    stop_signal: Option<Arc<AtomicBool>>,
    check_signal: Option<Arc<AtomicBool>>,
    remember_credentials: bool,
    stored_credentials: bool,
    autostart_enabled: bool,
    keepalive_preference: bool,
    window_handle: Option<AnyWindowHandle>,
    tray: Option<TrayRuntime>,
}

impl Dashboard {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut startup_logs = vec![LogEntry::new("欢迎使用 SZU 校园网保活。")];
        let saved = match szu_network_keepalive::storage::load_settings() {
            Ok(Some(saved)) => saved,
            Ok(None) => szu_network_keepalive::storage::SavedSettings::default(),
            Err(error) => {
                startup_logs.push(LogEntry::new(error.to_string()));
                szu_network_keepalive::storage::SavedSettings::default()
            }
        };
        let password_value = if saved.remember_password {
            match szu_network_keepalive::storage::load_password() {
                Ok(Some(password)) => password,
                Ok(None) => {
                    startup_logs.push(LogEntry::new(
                        "系统凭据库中没有找到已保存的密码，请重新输入。",
                    ));
                    String::new()
                }
                Err(error) => {
                    startup_logs.push(LogEntry::new(error.to_string()));
                    String::new()
                }
            }
        } else {
            String::new()
        };
        let stored_credentials = saved.remember_password;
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
            username,
            password,
            interval,
            retry_limit,
            cooldown,
            backoff: PortalBackoff::new(),
            mode: saved.mode,
            logged_in: false,
            advanced_open: false,
            login_error: None,
            running: false,
            checking: false,
            last_result: None,
            last_check: None,
            internet_state: "unknown".into(),
            logs: startup_logs,
            stick_logs: true,
            generation: 0,
            stop_signal: None,
            check_signal: None,
            remember_credentials: saved.remember_password,
            stored_credentials,
            autostart_enabled: szu_network_keepalive::startup::is_enabled(),
            keepalive_preference: saved.keepalive_enabled,
            window_handle: None,
            tray: None,
        };
        match TrayRuntime::new() {
            Ok(tray) => {
                dashboard.tray = Some(tray);
                dashboard.set_running_state(false);
            }
            Err(error) => dashboard.log(format!("系统托盘不可用：{error}")),
        }
        dashboard
    }

    /// 窗口每次重开都会换一个 Window，输入框状态里的焦点与窗口订阅都绑在旧窗口上，
    /// 所以重建三个输入框并沿用当前文本。
    fn rebind_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn settings_from_inputs(&mut self, cx: &App) -> Option<Settings> {
        let username = self.username.read(cx).value().to_string().trim().to_owned();
        if username.is_empty() {
            self.login_error = Some("请输入校园网账号".to_owned());
            return None;
        }
        let password = self.password.read(cx).value().to_string();
        if password.is_empty() {
            self.login_error = Some("请输入校园网密码".to_owned());
            return None;
        }
        let minutes = self
            .interval
            .read(cx)
            .value()
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|minutes| (0.5..=1440.0).contains(minutes));
        let Some(minutes) = minutes else {
            self.login_error = Some("检查间隔需在 0.5～1440 分钟之间".to_owned());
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
            self.login_error = Some("连续失败次数需在 3～10 之间".to_owned());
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
            self.login_error = Some("冷却时间需在 10～60 分钟之间".to_owned());
            return None;
        };
        Some(Settings {
            username,
            password,
            interval: Duration::from_secs_f64(minutes * 60.0),
            mode: self.mode,
            retry_limit,
            cooldown: Duration::from_secs_f64(cooldown_minutes * 60.0),
        })
    }

    fn persist_credentials(&mut self, cx: &App) -> bool {
        if self.remember_credentials {
            let password = self.password.read(cx).value().to_string();
            if let Err(error) = szu_network_keepalive::storage::save_password(&password) {
                self.login_error = Some(error.to_string());
                self.log(error.to_string());
                return false;
            }
            self.stored_credentials = true;
        } else if self.stored_credentials {
            if let Err(error) = szu_network_keepalive::storage::delete_password() {
                self.login_error = Some(error.to_string());
                self.log(error.to_string());
                return false;
            }
            self.stored_credentials = false;
        }
        true
    }

    fn persist_settings(&mut self, cx: &App, keepalive_enabled: bool) -> bool {
        let username = self.username.read(cx).value().to_string().trim().to_owned();
        let Some(minutes) = self
            .interval
            .read(cx)
            .value()
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|minutes| (0.5..=1440.0).contains(minutes))
        else {
            self.log("保活间隔无效，设置未能保存。".to_owned());
            return false;
        };
        let retry_limit = self
            .retry_limit
            .read(cx)
            .value()
            .to_string()
            .parse::<u32>()
            .ok()
            .filter(|limit| (3..=10).contains(limit))
            .unwrap_or(3);
        let cooldown_minutes = self
            .cooldown
            .read(cx)
            .value()
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|minutes| (10.0..=60.0).contains(minutes))
            .unwrap_or(30.0);
        let saved = szu_network_keepalive::storage::SavedSettings {
            username,
            interval_minutes: minutes,
            mode: self.mode,
            remember_password: self.remember_credentials,
            keepalive_enabled,
            retry_limit,
            cooldown_minutes,
        };
        if let Err(error) = szu_network_keepalive::storage::save_settings(&saved) {
            self.log(error.to_string());
            return false;
        }
        self.keepalive_preference = keepalive_enabled;
        true
    }

    fn login(&mut self, cx: &mut Context<Self>) {
        if self.running || self.checking {
            return;
        }
        self.login_error = None;
        let Some(settings) = self.settings_from_inputs(cx) else {
            cx.notify();
            return;
        };
        if !self.persist_credentials(cx) {
            cx.notify();
            return;
        }
        if !self.persist_settings(cx, true) {
            if self.remember_credentials {
                let _ = szu_network_keepalive::storage::delete_password();
                self.stored_credentials = false;
            }
            cx.notify();
            return;
        }
        self.backoff = PortalBackoff::new();
        self.begin_keepalive(settings, cx);
    }

    /// 开机自启动时沿用已保存的设置直接恢复保活，不写任何持久化数据。
    fn auto_login(&mut self, cx: &mut Context<Self>) {
        match self.settings_from_inputs(cx) {
            Some(settings) => self.begin_keepalive(settings, cx),
            None => self.log("自动启动时账号密码不完整，等待手动登录。".to_owned()),
        }
    }

    fn begin_keepalive(&mut self, settings: Settings, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        let check_signal = Arc::new(AtomicBool::new(false));
        self.stop_signal = Some(stop.clone());
        self.check_signal = Some(check_signal.clone());
        self.logged_in = true;
        self.login_error = None;
        self.set_running_state(true);
        self.checking = true;
        self.log(format!(
            "登录成功，开始保活，检查间隔 {} 分钟。",
            settings.interval.as_secs_f64() / 60.0
        ));
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                let Ok(order) = this.update(cx, |this, _| this.backoff.order()) else {
                    break;
                };
                let current_settings = settings.clone();
                let current_stop = stop.clone();
                let outcome = smol::unblock(move || {
                    check_once(&current_settings, true, &current_stop, &order)
                })
                .await;

                let should_continue = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        this.checking = false;
                        let should_continue = match outcome {
                            Ok(snapshot) => {
                                this.backoff.record(
                                    &snapshot.attempts,
                                    settings.retry_limit,
                                    settings.cooldown,
                                );
                                let needs_attention = snapshot.result.state == "needs_attention";
                                this.apply_snapshot(snapshot);
                                if needs_attention {
                                    this.end_session(
                                        "账号需要人工处理，已暂停自动重试。".to_owned(),
                                    );
                                    let _ = this.persist_settings(cx, false);
                                    false
                                } else {
                                    this.running
                                }
                            }
                            Err(error) => {
                                if !stop.load(Ordering::Relaxed) {
                                    this.log(format!("本轮检查失败：{error}"));
                                }
                                this.end_session(format!("保活已停止：{error}"));
                                let _ = this.persist_settings(cx, false);
                                false
                            }
                        };
                        if should_continue {
                            this.log(format!(
                                "下次检查：{} 分钟后（网络变化或系统唤醒会提前检查）。",
                                settings.interval.as_secs_f64() / 60.0
                            ));
                        }
                        cx.notify();
                        should_continue
                    })
                    .unwrap_or_default();
                if !should_continue {
                    break;
                }

                let wait_interval = settings.interval;
                let wait_stop = stop.clone();
                let wait_check = check_signal.clone();
                let should_check = smol::unblock(move || {
                    szu_network_keepalive::wait_for_next_check(
                        wait_interval,
                        &wait_stop,
                        &wait_check,
                    )
                })
                .await;
                if !should_check {
                    break;
                }
                let next_check = this.update(cx, |this, cx| {
                    if this.generation != generation || !this.running {
                        false
                    } else {
                        this.checking = true;
                        this.log("开始下一轮校园网状态检查。".to_owned());
                        cx.notify();
                        true
                    }
                });
                if !next_check.unwrap_or(false) {
                    break;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.checking = false;
                if this.generation == generation || !this.running {
                    this.set_running_state(false);
                    this.stop_signal = None;
                    this.check_signal = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn end_session(&mut self, reason: String) {
        self.set_running_state(false);
        self.stop_signal = None;
        self.logged_in = false;
        self.login_error = Some(reason.clone());
        self.log(reason);
    }

    fn logout(&mut self, cx: &mut Context<Self>) {
        if !self.logged_in && !self.checking {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if let Some(stop) = &self.stop_signal {
            stop.store(true, Ordering::Relaxed);
        }
        self.set_running_state(false);
        self.checking = false;
        self.logged_in = false;
        self.login_error = None;
        let persisted = self.persist_settings(cx, false);
        if !persisted {
            self.keepalive_preference = false;
            self.log("暂停状态未能写入设置；下次自动启动可能仍会尝试保活。".to_owned());
        }
        self.log("已注销：只停止保活，不会让账号从校园网下线。".to_owned());
        cx.notify();
    }

    fn start_one_shot(&mut self, cx: &mut Context<Self>) {
        if self.running {
            if let Some(check_signal) = &self.check_signal {
                // 手动检查时清空冷却，按当前区域把两个网关都试一遍。
                self.backoff.until = [None; 2];
                check_signal.store(true, Ordering::Relaxed);
                self.log("已请求立即检查，将在当前请求后执行。".to_owned());
                cx.notify();
            }
            return;
        }
        if self.checking {
            return;
        }
        let Some(settings) = self.settings_from_inputs(cx) else {
            cx.notify();
            return;
        };
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        self.stop_signal = Some(stop.clone());
        self.checking = true;
        self.log("开始立即检查。".to_owned());
        cx.notify();

        let order: Vec<&'static str> = match self.mode {
            Mode::Auto => PORTALS.to_vec(),
            Mode::Teaching => vec!["teaching"],
            Mode::Dorm => vec!["dorm"],
        };
        cx.spawn(async move |this, cx| {
            let outcome = smol::unblock(move || check_once(&settings, true, &stop, &order)).await;
            _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    this.checking = false;
                    this.stop_signal = None;
                    this.check_signal = None;
                    cx.notify();
                    return;
                }
                this.checking = false;
                this.stop_signal = None;
                match outcome {
                    Ok(snapshot) => this.apply_snapshot(snapshot),
                    Err(error) => {
                        this.login_error = Some(format!("检查失败：{error}"));
                        this.log(format!("检查失败：{error}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_snapshot(&mut self, snapshot: CheckSnapshot) {
        self.internet_state = snapshot.internet_state;
        self.last_check = Some(Local::now().format("%H:%M:%S").to_string());
        if snapshot.result.state != "online" || cfg!(feature = "http-dump") {
            for line in snapshot.trace {
                self.log(line);
            }
        }
        let result = snapshot.result;
        let state = match result.state {
            "online" => "已在线",
            "other_account" => "其他账号在线",
            "needs_attention" => "需要人工处理",
            "unreachable" => "认证入口不可达",
            _ => "未在线",
        };
        self.log(format!("{state}：{}", result.message));
        self.last_result = Some(result);
    }

    fn set_running_state(&mut self, running: bool) {
        self.running = running;
        if let Some(tray) = &self.tray {
            tray.set_running(running);
        }
    }

    fn log(&mut self, message: impl Into<String>) {
        const ENTRY_LIMIT: usize = 16 * 1024;
        let mut text = message.into();
        if text.len() > ENTRY_LIMIT {
            let mut cut = ENTRY_LIMIT;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            let removed = text.len() - cut;
            text.truncate(cut);
            text.push_str(&format!("…（已截断 {removed} 字节）"));
        }
        self.logs.push(LogEntry::new(text));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
        self.stick_logs = true;
    }

    fn write_log_file(&mut self, path: &std::path::Path) {
        match std::fs::write(path, self.log_lines().join("\n")) {
            Ok(()) => self.log(format!("日志已导出到 {}", path.display())),
            Err(error) => self.log(format!("导出日志失败：{error}")),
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
                        this.log(format!("无法打开保存对话框：{error}"));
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

    fn log_lines(&self) -> Vec<String> {
        self.logs
            .iter()
            .map(|entry| format!("{} {}", entry.at, entry.text))
            .collect()
    }

    fn mode_label(&self) -> &'static str {
        match self.mode {
            Mode::Auto => "自动",
            Mode::Teaching => "教学区",
            Mode::Dorm => "宿舍区",
        }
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
        if self.checking {
            return ("检查中", cx.theme().info);
        }
        match self.last_result.as_ref().map(|result| result.state) {
            Some("online") => ("已在线", cx.theme().success),
            Some("other_account") => ("其他账号在线", cx.theme().warning),
            Some("needs_attention") => ("需要处理", cx.theme().danger),
            Some("unreachable") => ("认证入口不可达", cx.theme().danger),
            Some(_) => ("未在线", cx.theme().warning),
            None => ("正在登录", cx.theme().muted_foreground),
        }
    }

    fn mode_button(
        &self,
        id: &'static str,
        label: &'static str,
        mode: Mode,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .secondary()
            .small()
            .selected(self.mode == mode)
            .disabled(self.running || self.checking)
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.mode = mode;
                cx.notify();
            }))
    }

    fn login_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let error = self.login_error.clone().map(|error| {
            div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(error)
                .into_any_element()
        });
        let advanced = self.advanced_section(cx);

        v_flex()
            .size_full()
            .items_center()
            .gap_4()
            .p_6()
            .pt(px(48.))
            .overflow_y_scrollbar()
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
                        Field::new()
                            .label("校园网账号")
                            .child(Input::new(&self.username).disabled(self.checking).w_full()),
                    )
                    .child(
                        Field::new().label("校园网密码").child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Input::new(&self.password)
                                        .content_type(InputContentType::Password)
                                        .disabled(self.checking)
                                        .w_full(),
                                )
                                .child(
                                    h_flex().child(
                                        Checkbox::new("remember-credentials")
                                            .checked(self.remember_credentials)
                                            .disabled(self.checking)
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
                            .label("登录")
                            .loading(self.checking)
                            .disabled(self.checking)
                            .on_click(cx.listener(|this, _, _, cx| this.login(cx))),
                    )
                    .child(advanced),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("关闭窗口后仍在托盘运行，可从托盘菜单重新打开。"),
            )
            .into_any_element()
    }

    fn advanced_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let summary = format!(
            "{} · {} 分钟 · 失败 {} 次冷却 {} 分钟 · 开机自启{}",
            self.mode_label(),
            self.interval_text(cx),
            self.retry_limit.read(cx).value(),
            self.cooldown.read(cx).value(),
            if self.autostart_enabled { "开" } else { "关" },
        );
        let body = self.advanced_open.then(|| {
            v_flex()
                .gap_3()
                .child(
                    Field::new()
                        .label("认证区域")
                        .description("自动模式会依次检查教学区和宿舍区。")
                        .child(h_flex().gap_2().children([
                            self.mode_button("mode-auto", "自动", Mode::Auto, cx),
                            self.mode_button("mode-teaching", "教学区", Mode::Teaching, cx),
                            self.mode_button("mode-dorm", "宿舍区", Mode::Dorm, cx),
                        ])),
                )
                .child(
                    Field::new().label("检查间隔").child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Input::new(&self.interval)
                                    .disabled(self.running || self.checking)
                                    .w(px(150.)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("分钟"),
                            ),
                    ),
                )
                .child(
                    Field::new()
                        .label("连续失败次数")
                        .description("同一区域登录连续失败多少次后停止重试，范围 3～10。")
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Input::new(&self.retry_limit)
                                        .disabled(self.running || self.checking)
                                        .w(px(150.)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("次"),
                                ),
                        ),
                )
                .child(
                    Field::new()
                        .label("失败冷却")
                        .description("冷却期间不再尝试该区域，范围 10～60 分钟。")
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Input::new(&self.cooldown)
                                        .disabled(self.running || self.checking)
                                        .w(px(150.)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("分钟"),
                                ),
                        ),
                )
                .child(
                    Field::new()
                        .label("开机自启动")
                        .description("登录系统时启动应用并恢复保活。")
                        .child(
                            Switch::new("autostart")
                                .checked(self.autostart_enabled)
                                .disabled(!szu_network_keepalive::startup::supported())
                                .label("登录系统时启动")
                                .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                                    match szu_network_keepalive::startup::set_enabled(*enabled) {
                                        Ok(()) => {
                                            this.autostart_enabled = *enabled;
                                            this.log(if *enabled {
                                                "已启用登录时启动。".to_owned()
                                            } else {
                                                "已关闭登录时启动。".to_owned()
                                            });
                                        }
                                        Err(error) => {
                                            this.log(format!("设置开机自启动失败：{error}"))
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element()
        });

        v_flex()
            .gap_3()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().font_medium().child("高级设置"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(summary),
                            ),
                    )
                    .child(
                        Button::new("toggle-advanced")
                            .ghost()
                            .small()
                            .label(if self.advanced_open {
                                "收起"
                            } else {
                                "展开"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.advanced_open = !this.advanced_open;
                                cx.notify();
                            })),
                    ),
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

    fn run_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let scroll = window.use_keyed_state("log-scroll", cx, |_, _| ScrollHandle::default());
        if std::mem::take(&mut self.stick_logs) {
            scroll.read(cx).scroll_to_bottom();
        }
        let (status, color) = self.status_text(cx);
        let account = self.username.read(cx).value().to_string();
        let internet = match self.internet_state.as_str() {
            "online" => "正常",
            "offline" => "不可用",
            _ => "尚未探测",
        };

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
                            .loading(self.checking)
                            .disabled(self.checking)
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
                    .child(self.info_item("认证区域", self.mode_label().to_owned(), cx))
                    .child(self.info_item(
                        "检查间隔",
                        format!("{} 分钟", self.interval_text(cx)),
                        cx,
                    ))
                    .child(self.info_item("外网连接", internet.to_owned(), cx))
                    .child(self.info_item(
                        "上次检查",
                        self.last_check.clone().unwrap_or_else(|| "—".to_owned()),
                        cx,
                    )),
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
                                            .disabled(self.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.export_logs(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("copy-logs")
                                            .ghost()
                                            .small()
                                            .label("复制全部")
                                            .disabled(self.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let text = this.log_lines().join("\n");
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text,
                                                ));
                                                this.log("已复制全部日志。".to_owned());
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("clear-logs")
                                            .ghost()
                                            .small()
                                            .label("清空")
                                            .disabled(self.logs.is_empty())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.logs.clear();
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .gap_1()
                            .p_4()
                            .rounded(cx.theme().radius_lg)
                            .bg(cx.theme().popover)
                            .border_1()
                            .border_color(cx.theme().border)
                            // Scrollable 用这个 id 在窗口里建自己的 ScrollHandle，
                            // run_view 里取同一个 id 才能滚到底。
                            .overflow_y_scrollbar()
                            .id("log-scroll")
                            .children(self.logs.iter().enumerate().map(|(index, entry)| {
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
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            line.clone(),
                                        ));
                                        this.log("已复制这一行日志。".to_owned());
                                        cx.notify();
                                    }))
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("关闭窗口后保活继续运行；可从托盘菜单重新打开或退出程序。"),
            )
            .into_any_element()
    }
}

impl Render for Dashboard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = if self.logged_in {
            self.run_view(window, cx)
        } else {
            self.login_view(cx)
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(content)
    }
}

fn window_options(cx: &mut App, show: bool) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(720.)), cx)),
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
        Ok(handle) => {
            dashboard.update(cx, |dashboard, _| dashboard.window_handle = Some(handle));
        }
        Err(error) => {
            dashboard.update(cx, |dashboard, _| {
                dashboard.log(format!("无法打开主界面：{error}"));
            });
        }
    }
}

fn spawn_tray_loop(dashboard: Entity<Dashboard>, cx: &mut App) {
    let Some(receiver) = dashboard.read(cx).tray.as_ref().map(TrayRuntime::receiver) else {
        return;
    };
    cx.spawn(async move |cx| {
        while let Ok(action) = receiver.recv().await {
            match action {
                TrayAction::Show => show_window(&dashboard, cx),
                TrayAction::Login => {
                    dashboard.update(cx, |dashboard, cx| dashboard.login(cx));
                }
                TrayAction::Logout => {
                    dashboard.update(cx, |dashboard, cx| dashboard.logout(cx));
                }
                TrayAction::Check => {
                    dashboard.update(cx, |dashboard, cx| dashboard.start_one_shot(cx));
                }
                TrayAction::Quit => {
                    dashboard.update(cx, |dashboard, _| {
                        if let Some(stop) = &dashboard.stop_signal {
                            stop.store(true, Ordering::Relaxed);
                        }
                        dashboard.set_running_state(false);
                    });
                    cx.update(|cx| cx.quit());
                    break;
                }
            }
        }
    })
    .detach();
}

fn main() {
    let launched_by_autostart = std::env::args_os().any(|argument| argument == "--autostart");
    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (window_handle, dashboard) = gpui_kit::open_window(
                window_options(cx, !launched_by_autostart),
                cx,
                |window, cx| cx.new(|cx| Dashboard::new(window, cx)),
            )
            .expect("Failed to open SZU Keepalive window");
            dashboard.update(cx, |dashboard, _| {
                dashboard.window_handle = Some(window_handle)
            });

            let has_tray = dashboard.read(cx).tray.is_some();
            if has_tray {
                spawn_tray_loop(dashboard.clone(), cx);
            } else {
                cx.set_quit_mode(QuitMode::LastWindowClosed);
            }

            if launched_by_autostart {
                dashboard.update(cx, |dashboard, cx| {
                    if dashboard.keepalive_preference {
                        dashboard.auto_login(cx);
                    }
                });
                if has_tray {
                    let _ = window_handle.update(cx, |_, window, _| window.remove_window());
                    dashboard.update(cx, |dashboard, _| dashboard.window_handle = None);
                } else {
                    cx.quit();
                }
            }
        });
}
