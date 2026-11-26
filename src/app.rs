//! Top-level component: restore → login → devices → per-device port map.

use crate::backend;
use crate::devices::Devices;
use crate::host_page::HostPage;
use crate::login::Login;
use crate::portmap::PortMap;
use ratatui_kit::prelude::*;
use ratatui_kit::ratatui::{
    buffer::Buffer,
    layout::{Constraint, Direction, Rect},
    style::{Style, Stylize},
    text::Line,
    widgets::{Block, Paragraph, Widget},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    /// 启动中:先验证缓存的登录态,再决定进登录页还是设备页。
    Restore,
    Login,
    Devices,
    Host,
    PortMap(String),
}

#[component]
fn App(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let page = hooks.use_state(|| Page::Restore);
    // 登录页开屏要显示的提示(缓存的 token 为什么不能用)。
    let mut login_note = hooks.use_state(|| None::<String>);

    // 启动第一步:验证保存的登录态。有效直接进设备页,绝不碰登录
    // 二维码;没有 token 或已失效才进登录页。
    let mut restore_page = page.clone();
    hooks.use_future(async move {
        let note = match backend::restore_saved_session().await {
            backend::RestoreOutcome::Restored => {
                restore_page.set(Page::Devices);
                return;
            }
            backend::RestoreOutcome::NoSession => None,
            backend::RestoreOutcome::InvalidCredentials => {
                Some("已保存的登录态已失效,请重新扫码".to_string())
            }
            backend::RestoreOutcome::Failed(message) => {
                Some(format!("无法验证保存的登录态({message}),请重新扫码"))
            }
        };
        login_note.set(note);
        restore_page.set(Page::Login);
    });

    let current = page.read().clone();
    if current == Page::Restore {
        element!(View(
            flex_direction: Direction::Vertical,
            width: Constraint::Percentage(100),
            height: Constraint::Percentage(100),
        ) {
            widget(RestoreWidget)
        })
    } else if current == Page::Login {
        let note = login_note.read().clone();
        element!(View(
            flex_direction: Direction::Vertical,
            width: Constraint::Percentage(100),
            height: Constraint::Percentage(100),
        ) {
            Login(page: page.clone(), note: note)
        })
    } else if current == Page::Devices {
        element!(View(
            flex_direction: Direction::Vertical,
            width: Constraint::Percentage(100),
            height: Constraint::Percentage(100),
        ) {
            Devices(page: page.clone())
        })
    } else if current == Page::Host {
        element!(View(
            flex_direction: Direction::Vertical,
            width: Constraint::Percentage(100),
            height: Constraint::Percentage(100),
        ) {
            HostPage(page: page.clone())
        })
    } else {
        let Page::PortMap(device_id) = current else {
            unreachable!("前三个分支已覆盖其余取值");
        };
        element!(View(
            flex_direction: Direction::Vertical,
            width: Constraint::Percentage(100),
            height: Constraint::Percentage(100),
        ) {
            PortMap(page: page.clone(), device_id: device_id)
        })
    }
}

/// Entry: run the fullscreen TUI until the user quits. Mouse capture is
/// required: built-in modals register pointer handlers and panic without it.
pub async fn run() -> anyhow::Result<()> {
    ratatui_kit::element!(App)
        .fullscreen_with(RunOptions {
            mouse: true,
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// 启动验证页:与其余页面同款的青色边框卡片(标题 " uunet "),居中一行提示。
#[derive(Clone)]
struct RestoreWidget;

impl Widget for RestoreWidget {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(Line::from(" uunet ").cyan().bold())
            .border_style(Style::new().cyan());
        let inner = block.inner(area);
        block.render(area, buf);
        Paragraph::new(Line::from("正在验证已保存的登录态…").centered()).render(inner, buf);
    }
}
