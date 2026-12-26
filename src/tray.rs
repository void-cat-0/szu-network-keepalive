use std::cell::RefCell;
use std::sync::Arc;

use smol::channel::Receiver;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::service::ServiceState;
use crate::session::State;

#[derive(Clone, Copy, Debug)]
pub enum TrayAction {
    Show,
    Login,
    Logout,
    Check,
    Quit,
}

pub struct TrayRuntime {
    _icon: TrayIcon,
    receiver: Receiver<TrayAction>,
    check_item: MenuItem,
    login_item: MenuItem,
    logout_item: MenuItem,
    /// 菜单最上面那两行状态（不可点）。
    status_item: MenuItem,
    detail_item: MenuItem,
    /// 上一次摆上去的内容：状态推送很频繁，内容没变就别去动菜单。
    shown: RefCell<(String, String, bool, Connection)>,
}

impl TrayRuntime {
    pub fn new() -> Result<Self, String> {
        let menu = Menu::new();
        // 两行状态放在最上面：不进菜单就能看见“现在是不是在线”。
        let status_item = MenuItem::with_id("status", "后台服务未连接", false, None);
        let detail_item = MenuItem::with_id("detail", "正在重连…", false, None);
        let open = MenuItem::with_id("open-window", "打开主界面", true, None);
        let check = MenuItem::with_id("check-now", "立即检查", true, None);
        let login = MenuItem::with_id("login", "登录", false, None);
        let logout = MenuItem::with_id("logout", "注销", false, None);
        let quit = MenuItem::with_id("quit-app", "退出程序（保活继续）", true, None);
        menu.append_items(&[
            &status_item,
            &detail_item,
            &PredefinedMenuItem::separator(),
            &open,
            &PredefinedMenuItem::separator(),
            &check,
            &login,
            &logout,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|error| format!("无法创建托盘菜单：{error}"))?;

        let open_id = open.id().clone();
        let check_id = check.id().clone();
        let login_id = login.id().clone();
        let logout_id = logout.id().clone();
        let quit_id = quit.id().clone();
        let (sender, receiver) = smol::channel::unbounded();
        let menu_sender = sender.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let action = if event.id == open_id {
                Some(TrayAction::Show)
            } else if event.id == check_id {
                Some(TrayAction::Check)
            } else if event.id == login_id {
                Some(TrayAction::Login)
            } else if event.id == logout_id {
                Some(TrayAction::Logout)
            } else if event.id == quit_id {
                Some(TrayAction::Quit)
            } else {
                None
            };
            if let Some(action) = action {
                let _ = menu_sender.try_send(action);
            }
        })));

        TrayIconEvent::set_event_handler(Some(move |event| {
            let show = match event {
                TrayIconEvent::Click { button, .. } => button == MouseButton::Left,
                TrayIconEvent::DoubleClick { .. } => true,
                _ => false,
            };
            if show {
                let _ = sender.try_send(TrayAction::Show);
            }
        }));

        let icon = Icon::from_rgba(tray_image(), 32, 32)
            .map_err(|error| format!("无法创建托盘图标：{error}"))?;
        let icon = TrayIconBuilder::new()
            .with_tooltip(concat!("SZU 校园网保活 v", env!("CARGO_PKG_VERSION")))
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|error| format!("无法创建系统托盘图标：{error}"))?;

        Ok(Self {
            _icon: icon,
            receiver,
            check_item: check,
            login_item: login,
            logout_item: logout,
            status_item,
            detail_item,
            shown: RefCell::new((
                String::new(),
                String::new(),
                true,
                Connection::ServiceDown(ServiceState::NotInstalled),
            )),
        })
    }

    pub fn receiver(&self) -> Receiver<TrayAction> {
        self.receiver.clone()
    }

    /// 按引擎推来的状态摆正菜单：两行状态文字、登录/注销是否可用、悬停提示。
    ///
    /// `connection` 是界面到引擎这条 IPC 的连接状态：连不上时状态是空的，
    /// 得说清楚“不知道”而不是显示成“未保活”。
    pub fn update(&self, state: &State, connection: Connection) {
        let (status, detail) = status_lines(state, connection);
        let mut shown = self.shown.borrow_mut();
        if shown.0 == status
            && shown.1 == detail
            && shown.2 == state.running
            && shown.3 == connection
        {
            return;
        }
        *shown = (status.clone(), detail.clone(), state.running, connection);
        self.status_item.set_text(&status);
        self.detail_item.set_text(&detail);
        let live = connection == Connection::Live;
        self.check_item.set_enabled(live && state.running);
        self.login_item.set_enabled(live && !state.running);
        self.logout_item.set_enabled(live && state.running);
        let _ = self._icon.set_tooltip(Some(format!(
            "SZU 校园网保活 v{} · {status}",
            env!("CARGO_PKG_VERSION")
        )));
    }
}

/// 界面到引擎的连接：三者决定菜单最上面那两行说什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    /// 连上了，状态就是引擎推来的那一份。
    Live,
    /// 服务在跑，但这条连接没建起来或刚断；界面每 3 秒重连一次。
    Reconnecting,
    /// 服务自己没在跑（没装、已停止、正在启停）——这时重连也没用。
    ServiceDown(ServiceState),
}

/// 菜单顶部的两行字：第一行是状态，第二行是细节。
fn status_lines(state: &State, connection: Connection) -> (String, String) {
    match connection {
        Connection::Live => {}
        Connection::Reconnecting => {
            return (
                "后台服务未连接".to_owned(),
                "正在重连，保活状态未知".to_owned(),
            );
        }
        Connection::ServiceDown(service) => {
            return (
                if service == ServiceState::NotInstalled {
                    "后台服务未安装".to_owned()
                } else {
                    format!("后台服务{}", service.label())
                },
                "打开主界面可以启动或重新安装".to_owned(),
            );
        }
    }
    if !state.running {
        return ("未保活".to_owned(), "点「登录」开始保活".to_owned());
    }
    let status = if state.checking {
        "检查中…".to_owned()
    } else {
        state.last_result.as_ref().map_or_else(
            || "尚未检查".to_owned(),
            |result| result.state.label().to_owned(),
        )
    };
    let mut detail = Vec::new();
    if let Some(result) = &state.last_result
        && !result.ip.is_empty()
    {
        detail.push(format!("本机 IP {}", result.ip));
    }
    detail.push(match &state.last_check {
        Some(time) => format!("{time} 检查"),
        None => "还没有检查记录".to_owned(),
    });
    (format!("保活中 · {status}"), detail.join(" · "))
}

fn tray_image() -> Vec<u8> {
    let mut image = vec![0; 32 * 32 * 4];
    for y in 0..32 {
        for x in 0..32 {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let radius = (dx * dx + dy * dy).sqrt();
            if radius > 14.0 {
                continue;
            }
            let mut color = [45, 112, 205, 255];
            let ring = (radius - 10.7).abs() < 1.0;
            let meridian = dx.abs() < 1.0 && dy.abs() < 9.5;
            let equator = dy.abs() < 1.0 && dx.abs() < 9.5;
            let oval = ((dx / 5.0).powi(2) + (dy / 10.0).powi(2) - 1.0).abs() < 0.16;
            if ring || meridian || equator || oval {
                color = [255, 255, 255, 255];
            }
            let offset = (y * 32 + x) * 4;
            image[offset..offset + 4].copy_from_slice(&color);
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckResult, CheckState};

    fn running_with(state: CheckState, ip: &str) -> State {
        State {
            running: true,
            last_result: Some(CheckResult {
                state,
                message: String::new(),
                portal: None,
                account: "2026270316".to_owned(),
                ip: ip.to_owned(),
            }),
            last_check: Some("18:42:10".to_owned()),
            ..State::default()
        }
    }

    #[test]
    fn 未保活时提示去登录() {
        let (status, detail) = status_lines(&State::default(), Connection::Live);
        assert_eq!(status, "未保活");
        assert!(detail.contains("登录"));
    }

    #[test]
    fn 保活中带上检查结果与本机地址() {
        let state = running_with(CheckState::Online, "172.30.34.70");
        let (status, detail) = status_lines(&state, Connection::Live);
        assert_eq!(status, "保活中 · 已在线");
        assert_eq!(detail, "本机 IP 172.30.34.70 · 18:42:10 检查");
    }

    #[test]
    fn 还没检查过时说清楚() {
        let state = State {
            running: true,
            ..State::default()
        };
        let (status, detail) = status_lines(&state, Connection::Live);
        assert_eq!(status, "保活中 · 尚未检查");
        assert_eq!(detail, "还没有检查记录");
    }

    #[test]
    fn 连不上与没在跑是两件事() {
        let state = State::default();
        let (status, _) = status_lines(&state, Connection::Reconnecting);
        assert_eq!(status, "后台服务未连接");
        let (status, detail) = status_lines(&state, Connection::ServiceDown(ServiceState::Stopped));
        assert_eq!(status, "后台服务已停止");
        assert!(detail.contains("主界面"));
        let (status, _) = status_lines(&state, Connection::ServiceDown(ServiceState::NotInstalled));
        assert_eq!(status, "后台服务未安装");
    }
}
