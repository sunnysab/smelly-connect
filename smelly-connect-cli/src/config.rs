use serde::Deserialize;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use x509_cert::Certificate;
use x509_cert::der::Decode;

use crate::cli::ProxyCommand;
use crate::error::CliError;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub vpn: VpnConfig,
    pub pool: PoolConfig,
    pub accounts: Vec<AccountConfig>,
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
    #[serde(default)]
    pub management: ManagementConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VpnConfig {
    pub server: String,
    // 旧配置使用 enable_icmp_keepalive。
    #[serde(default = "default_enable_keepalive", alias = "enable_icmp_keepalive")]
    pub enable_keepalive: bool,
    pub default_keepalive_host: Option<String>,
    #[serde(default = "default_keepalive_interval_secs")]
    pub keepalive_interval_secs: u64,
    #[serde(default)]
    pub ca_cert: Option<String>,
    #[serde(default)]
    pub insecure_skip_verify: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PoolConfig {
    pub min_pool_size: usize,
    pub connect_timeout_secs: u64,
    pub session_connect_timeout_secs: Option<u64>,
    pub healthcheck_interval_secs: u64,
    pub backoff_base_secs: u64,
    pub backoff_max_secs: u64,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            min_pool_size: 1,
            connect_timeout_secs: 20,
            session_connect_timeout_secs: None,
            healthcheck_interval_secs: 60,
            backoff_base_secs: 30,
            backoff_max_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountConfig {
    pub name: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub upstream_tcp_connect_timeout_secs: Option<u64>,
    #[serde(default)]
    pub shutdown_drain_timeout_secs: Option<u64>,
    pub http: ListenerConfig,
    pub socks5: Socks5Config,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ListenerConfig {
    pub enabled: bool,
    pub listen: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Socks5Config {
    pub enabled: bool,
    pub listen: String,
    #[serde(default)]
    pub udp_associate_idle_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    pub allow_all: bool,
    pub default_action: RoutingDefaultAction,
    pub domain_rules: Vec<LocalDomainRuleConfig>,
    pub ip_rules: Vec<LocalIpRuleConfig>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RoutingDefaultAction {
    #[default]
    Direct,
    Block,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalDomainRuleConfig {
    pub domain: String,
    #[serde(default = "default_port_min")]
    pub port_min: u16,
    #[serde(default = "default_port_max")]
    pub port_max: u16,
    #[serde(
        default = "default_protocol",
        deserialize_with = "deserialize_route_protocol"
    )]
    pub protocol: smelly_connect::RouteProtocol,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalIpRuleConfig {
    pub ip_min: String,
    pub ip_max: Option<String>,
    #[serde(default = "default_port_min")]
    pub port_min: u16,
    #[serde(default = "default_port_max")]
    pub port_max: u16,
    #[serde(
        default = "default_protocol",
        deserialize_with = "deserialize_route_protocol"
    )]
    pub protocol: smelly_connect::RouteProtocol,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ManagementConfig {
    pub enabled: bool,
    pub listen: String,
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:9090".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub mode: LoggingMode,
    pub level: LoggingLevel,
    pub file: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            mode: LoggingMode::Stdout,
            level: LoggingLevel::Info,
            file: "smelly-connect.log".to_string(),
        }
    }
}

fn default_port_min() -> u16 {
    1
}

fn default_port_max() -> u16 {
    65535
}

fn default_protocol() -> smelly_connect::RouteProtocol {
    smelly_connect::RouteProtocol::All
}

fn deserialize_route_protocol<'de, D>(
    deserializer: D,
) -> Result<smelly_connect::RouteProtocol, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    smelly_connect::RouteProtocol::from_str(&value).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoggingMode {
    #[serde(rename = "stdout")]
    #[default]
    Stdout,
    #[serde(rename = "file")]
    File,
    #[serde(rename = "stdout+file")]
    StdoutAndFile,
    #[serde(rename = "off")]
    Off,
}

impl LoggingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::File => "file",
            Self::StdoutAndFile => "stdout+file",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoggingLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

impl LoggingLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

impl AppConfig {
    pub fn server_cert_policy(&self) -> Result<smelly_connect::ServerCertPolicy, CliError> {
        if self.vpn.insecure_skip_verify {
            return Ok(smelly_connect::ServerCertPolicy::InsecureSkipVerify);
        }

        match self.vpn.ca_cert.as_deref() {
            Some(path) => load_custom_root_certificates(Path::new(path))
                .map(smelly_connect::ServerCertPolicy::VerifyWithCustomRoots),
            None => Ok(smelly_connect::ServerCertPolicy::Verify),
        }
    }

    /// 返回保活目标和间隔；关闭保活或未设置目标时返回 `None`。
    pub fn keepalive(
        &self,
    ) -> Result<Option<(smelly_connect::HttpKeepAliveTarget, Duration)>, CliError> {
        let Some(host) = self
            .vpn
            .default_keepalive_host
            .as_deref()
            .filter(|_| self.vpn.enable_keepalive)
        else {
            return Ok(None);
        };
        if self.vpn.keepalive_interval_secs == 0 {
            return Err(CliError::Config(
                "vpn.keepalive_interval_secs must be greater than zero".to_string(),
            ));
        }
        let target = host
            .parse()
            .map_err(|err: std::io::Error| CliError::Config(err.to_string()))?;
        Ok(Some((
            target,
            Duration::from_secs(self.vpn.keepalive_interval_secs),
        )))
    }

    pub fn session_connect_timeout(&self) -> Duration {
        Duration::from_secs(
            self.pool
                .session_connect_timeout_secs
                .unwrap_or(self.pool.connect_timeout_secs)
                .max(1),
        )
    }

    pub fn upstream_tcp_connect_timeout(&self) -> Duration {
        Duration::from_secs(
            self.proxy
                .upstream_tcp_connect_timeout_secs
                .unwrap_or(self.pool.connect_timeout_secs)
                .max(1),
        )
    }

    pub fn shutdown_drain_timeout(&self) -> Duration {
        Duration::from_secs(self.proxy.shutdown_drain_timeout_secs.unwrap_or(30))
    }

    pub fn udp_associate_idle_timeout(&self) -> Option<Duration> {
        self.proxy
            .socks5
            .udp_associate_idle_timeout_secs
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs)
    }
}

fn default_enable_keepalive() -> bool {
    true
}

fn default_keepalive_interval_secs() -> u64 {
    10
}

fn load_custom_root_certificates(path: &Path) -> Result<Vec<Vec<u8>>, CliError> {
    let pem_or_der = fs::read(path).map_err(|err| {
        CliError::Config(format!(
            "failed to read vpn.ca_cert {}: {err}",
            path.display()
        ))
    })?;

    if looks_like_pem_certificate_bundle(&pem_or_der) {
        let certs = rustls_pemfile::certs(&mut Cursor::new(&pem_or_der))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                CliError::Config(format!(
                    "failed to parse PEM certificates from vpn.ca_cert {}: {err}",
                    path.display()
                ))
            })?;
        if certs.is_empty() {
            return Err(CliError::Config(format!(
                "vpn.ca_cert {} did not contain any PEM certificates",
                path.display()
            )));
        }
        return Ok(certs.into_iter().map(|cert| cert.to_vec()).collect());
    }

    Certificate::from_der(&pem_or_der).map_err(|err| {
        CliError::Config(format!(
            "vpn.ca_cert {} is neither a PEM certificate bundle nor a valid DER certificate: {err}",
            path.display()
        ))
    })?;
    Ok(vec![pem_or_der])
}

fn looks_like_pem_certificate_bundle(contents: &[u8]) -> bool {
    contents
        .trim_ascii_start()
        .starts_with(b"-----BEGIN CERTIFICATE-----")
}

pub fn load_typed(path: impl AsRef<Path>) -> Result<AppConfig, CliError> {
    let body = std::fs::read_to_string(path).map_err(|err| CliError::Config(err.to_string()))?;
    toml::from_str(&body).map_err(|err| CliError::Config(err.to_string()))
}

pub(crate) fn apply_proxy_overrides(cfg: &mut AppConfig, command: &ProxyCommand) {
    if let Some(min_pool_size) = command.min_pool_size {
        cfg.pool.min_pool_size = min_pool_size;
    }
    if let Some(listen_http) = &command.listen_http {
        cfg.proxy.http.listen = listen_http.clone();
    }
    if let Some(listen_socks5) = &command.listen_socks5 {
        cfg.proxy.socks5.listen = listen_socks5.clone();
    }
    if let Some(keepalive_host) = &command.keepalive_host {
        cfg.vpn.default_keepalive_host = Some(keepalive_host.clone());
    }
    if command.allow_all {
        cfg.routing.allow_all = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keepalive_with(
        vpn: &str,
    ) -> Result<Option<(smelly_connect::HttpKeepAliveTarget, Duration)>, CliError> {
        let vpn: VpnConfig = toml::from_str(&format!("server = \"vpn.test\"\n{vpn}")).unwrap();
        let mut cfg: AppConfig = toml::from_str(include_str!("../../config.toml.example")).unwrap();
        cfg.vpn = vpn;
        cfg.keepalive()
    }

    #[test]
    fn keepalive_interval_is_configurable() {
        let host = "default_keepalive_host = \"keep.test\"";
        let target = "keep.test".parse().unwrap();
        assert_eq!(
            keepalive_with(host).unwrap(),
            Some((target, Duration::from_secs(10)))
        );
        let (_, interval) = keepalive_with(&format!("{host}\nkeepalive_interval_secs = 45"))
            .unwrap()
            .unwrap();
        assert_eq!(interval, Duration::from_secs(45));
        assert!(keepalive_with(&format!("{host}\nkeepalive_interval_secs = 0")).is_err());
    }

    #[test]
    fn keepalive_can_be_disabled_by_old_or_new_name() {
        assert_eq!(keepalive_with("").unwrap(), None);
        for name in ["enable_keepalive", "enable_icmp_keepalive"] {
            let vpn = format!("default_keepalive_host = \"keep.test\"\n{name} = false");
            assert_eq!(keepalive_with(&vpn).unwrap(), None);
        }
    }

    #[test]
    fn https_keepalive_target_is_rejected() {
        assert!(keepalive_with("default_keepalive_host = \"https://keep.test/\"").is_err());
    }
}
