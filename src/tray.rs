use std::sync::Arc;

use smol::channel::Receiver;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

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
    login_item: MenuItem,
    logout_item: MenuItem,
}

impl TrayRuntime {
    pub fn new() -> Result<Self, String> {
        let menu = Menu::new();
        let open = MenuItem::with_id("open-window", "打开主界面", true, None);
        let check = MenuItem::with_id("check-now", "立即检查", true, None);
        let login = MenuItem::with_id("login", "登录", false, None);
        let logout = MenuItem::with_id("logout", "注销", false, None);
        let quit = MenuItem::with_id("quit-app", "退出程序", true, None);
        menu.append_items(&[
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
            .with_tooltip("SZU 校园网保活")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|error| format!("无法创建系统托盘图标：{error}"))?;

        Ok(Self {
            _icon: icon,
            receiver,
            login_item: login,
            logout_item: logout,
        })
    }

    pub fn receiver(&self) -> Receiver<TrayAction> {
        self.receiver.clone()
    }

    pub fn set_running(&self, running: bool) {
        self.login_item.set_enabled(!running);
        self.logout_item.set_enabled(running);
    }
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
