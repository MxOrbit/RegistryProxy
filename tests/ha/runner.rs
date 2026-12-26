use registry_proxy::{Config, serve, serve_with_client_options};
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let seconds = |name: &str, fallback: u64| {
        std::env::var(name).map_or(fallback, |raw| raw.parse().unwrap())
    };
    registry_proxy::configure_lab(
        seconds("HA_TEST_GRACE_SECS", 600),
        seconds("HA_TEST_PROTECTION_SECS", 86400),
        seconds("HA_TEST_PAGE_SIZE", 256) as i32,
        seconds("HA_TEST_LEASE_SECS", 60),
    );
    let mut config = Config::from_env().expect("invalid test configuration");
    if let Some(path) = std::env::var_os("TEST_CA") {
        let cert = reqwest::Certificate::from_pem(&std::fs::read(path).unwrap()).unwrap();
        let overrides: std::collections::BTreeMap<String, std::net::SocketAddr> =
            serde_json::from_str(&std::env::var("TEST_RESOLVE").unwrap_or_else(|_| "{}".into()))
                .unwrap();
        return serve_with_client_options(config, |builder| {
            let mut builder = builder.tls_certs_only([cert.clone()]);
            for (name, address) in &overrides {
                builder = builder.resolve(name, *address);
            }
            builder
        })
        .await;
    }
    config.upstream_scheme = "http".into();
    serve(config).await
}
