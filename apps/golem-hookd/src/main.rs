use anyhow::{Context, Result};
use clap::Parser;
use golem_hookd::{router_with_limits, Limits, LONGEST_PENALTY};
use reqwest::Url;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Forward POST /hooks/{hook} to golemd's /pushes/{hook}, holding no credentials"
)]
struct Cli {
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long, default_value = "http://127.0.0.1:7474")]
    golemd: Url,
    #[arg(long, default_value_t = Limits::default().max_in_flight, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    max_in_flight: usize,
    #[arg(long, default_value_t = Limits::default().per_client_per_second, value_parser = clap::value_parser!(u32).range(1..))]
    per_client_per_second: u32,
    #[arg(long, default_value_t = Limits::default().per_client_burst, value_parser = clap::value_parser!(u32).range(1..))]
    per_client_burst: u32,
    #[arg(long, default_value_t = Limits::default().failures_before_block, value_parser = clap::value_parser!(u32).range(1..))]
    failures_before_block: u32,
    #[arg(long, default_value_t = Limits::default().failure_window.as_secs(), value_parser = clap::value_parser!(u64).range(1..=LONGEST_PENALTY.as_secs()))]
    failure_window_secs: u64,
    #[arg(long, default_value_t = Limits::default().block_duration.as_secs(), value_parser = clap::value_parser!(u64).range(1..=LONGEST_PENALTY.as_secs()))]
    block_secs: u64,
    #[arg(long, default_value_t = Limits::default().max_clients, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    max_clients: usize,
    #[arg(long, default_value_t = Limits::default().upstream_timeout.as_secs(), value_parser = clap::value_parser!(u64).range(1..))]
    upstream_timeout_secs: u64,
}

impl Cli {
    fn limits(&self) -> Limits {
        Limits {
            max_in_flight: self.max_in_flight,
            per_client_per_second: self.per_client_per_second,
            per_client_burst: self.per_client_burst,
            failures_before_block: self.failures_before_block,
            failure_window: Duration::from_secs(self.failure_window_secs),
            block_duration: Duration::from_secs(self.block_secs),
            max_clients: self.max_clients,
            upstream_timeout: Duration::from_secs(self.upstream_timeout_secs),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    let app = router_with_limits(cli.golemd.clone(), cli.limits());
    let listener = TcpListener::bind(cli.listen)
        .await
        .with_context(|| format!("bind {}", cli.listen))?;
    info!(listen = %cli.listen, golemd = %cli.golemd, "golem-hookd forwarding");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    fn parse_with(flag: &str, value: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(["golem-hookd", "--listen", "127.0.0.1:7475", flag, value])
    }

    #[test]
    fn a_limit_of_zero_or_a_penalty_longer_than_a_day_is_refused() {
        for (flag, refused, accepted) in [
            ("--max-in-flight", "0", "1"),
            ("--per-client-per-second", "0", "1"),
            ("--per-client-burst", "0", "1"),
            ("--failures-before-block", "0", "1"),
            ("--failure-window-secs", "0", "1"),
            ("--failure-window-secs", "86401", "86400"),
            ("--block-secs", "0", "1"),
            ("--block-secs", "86401", "86400"),
            ("--max-clients", "0", "1"),
            ("--upstream-timeout-secs", "0", "1"),
        ] {
            assert!(parse_with(flag, refused).is_err(), "{flag} {refused}");
            assert!(parse_with(flag, accepted).is_ok(), "{flag} {accepted}");
        }
    }
}
