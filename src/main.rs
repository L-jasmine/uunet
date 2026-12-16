//! uunet — 扫码登录 + 端口映射的终端组网工具(类 tailnet,基于 ratatui-kit)。
//!
//! `backend` 提供真实账号接口和离线 mock；`controller` 和 `host` 管理映射会话。

use anyhow::Result;
use clap::Parser;

mod app;
mod backend;
mod capability;
mod controller;
mod devices;
// 以下两个模块整体保留(协议栈拷贝),当前仅部分路径启用,未用项暂不删除。
#[allow(dead_code)]
mod fec;
mod forward;
mod host;
mod host_page;
#[allow(dead_code)]
mod kcp;
mod login;
mod network;
mod pb;
mod peer;
mod portmap;
mod rtc;
mod signal;

#[derive(Parser)]
#[command(
    name = "uunet",
    version,
    about = "uunet — 扫码登录 + 端口映射的终端组网工具"
)]
struct Cli {
    /// 使用离线 mock 后端(不访问网络,二维码自动走完登录流程)
    #[arg(long)]
    mock: bool,
    /// 登录成功后启动被控服务(在线 + 仅端口转发)
    #[arg(long)]
    host: bool,
    /// 仅转发数据，关闭手动连接有屏设备时默认的 20 秒真实屏幕预热（停屏后可能仍接收音频）
    #[arg(long="no-screen-warmup",action=clap::ArgAction::SetFalse)]
    screen_warmup: bool,
    /// 日志过滤器；排查传输问题时使用 --log-level warn,uunet=debug
    #[arg(long, global = true)]
    log_level: Option<String>,
}

#[test]
fn screen_warmup_defaults_on_with_explicit_opt_out() {
    assert!(Cli::try_parse_from(["uunet"]).unwrap().screen_warmup);
    assert!(
        !Cli::try_parse_from(["uunet", "--no-screen-warmup"])
            .unwrap()
            .screen_warmup
    );
    for flag in ["--screen-keepalive", "--media-feedback"] {
        assert!(Cli::try_parse_from(["uunet", flag]).is_err());
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _log_guard = init_tracing(cli.log_level.as_deref());
    // reqwest 用 rustls-no-provider,必须先装好加密提供者(ring)。
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("安装 rustls ring 加密提供者失败");
    backend::init(cli.mock);
    if cli.screen_warmup && !cli.mock {
        controller::enable_screen_warmup();
    }
    tracing::info!("uunet 启动:mock={} host={}", cli.mock, cli.host);
    if cli.host {
        host::enable_at_startup();
    }
    let outcome = app::run().await;
    controller::shutdown_warmups().await;
    outcome
}

/// 日志写 `~/.uunet/logs/uunet.log`(按天滚动),仿 vibegate 的
/// ~/.vibegate/logs 模式;RUST_LOG / --log-level 照常过滤。
fn init_tracing(filter: Option<&str>) -> tracing_appender::non_blocking::WorkerGuard {
    const DEFAULT: &str = "warn,uunet=info";
    use tracing_subscriber::EnvFilter;
    let filter = filter
        .map(str::to_owned)
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| DEFAULT.into());
    let dir = std::env::var("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".uunet/logs"))
        .unwrap_or_else(|_| std::path::PathBuf::from("/tmp/uunet-logs"));
    let _ = std::fs::create_dir_all(&dir);
    let appender = tracing_appender::rolling::daily(dir, "uunet.log");
    // NonBlocking 的 worker guard 必须活到进程结束,否则日志丢失。
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new(DEFAULT)))
        .with_writer(writer)
        .try_init();
    guard
}
