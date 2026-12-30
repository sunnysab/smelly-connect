use std::collections::HashMap;
use std::io::{self, IoSlice};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::domain::route_policy::RoutePolicy;
use crate::error::{Error, ProxyError, RouteDecisionError, TransportError};
use crate::proxy::http::ProxyHandle;
use crate::resolver::SessionResolver;
use crate::resource::{DomainRule, IpRule, ResourceSet};
use crate::runtime::tasks::keepalive::{HttpKeepAliveTarget, KeepaliveHandle};
use crate::target::TargetAddr;
use crate::transport::{TransportStack, VpnStream, VpnUdpSocket};
use crate::{RouteProtocol, domain::route_match};

/// 隧道没有收到任何数据时，连续多少次保活失败才判定会话失效。
const KEEPALIVE_FAILURE_THRESHOLD: u32 = 3;

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

mod inner;
mod runtime;

use inner::SessionInner;
pub(crate) use runtime::SessionReqwestProxy;
use runtime::SessionRuntime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutePlan {
    VpnResolved(SocketAddr),
    Direct(SocketAddr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IcmpKeepAliveTarget {
    Ip(Ipv4Addr),
    Host(String),
}

#[derive(Clone)]
pub struct SessionUdpSocket {
    session: EasyConnectSession,
    socket: VpnUdpSocket,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalRouteOverrides {
    domain_rules: HashMap<String, DomainRule>,
    ip_rules: Vec<IpRule>,
}

impl LocalRouteOverrides {
    pub fn new(domain_rules: HashMap<String, DomainRule>, ip_rules: Vec<IpRule>) -> Self {
        let domain_rules = domain_rules
            .into_iter()
            .map(|(domain, rule)| (normalize_override_domain(&domain), rule))
            .collect();
        Self {
            domain_rules,
            ip_rules,
        }
    }

    pub fn domain_rules(&self) -> &HashMap<String, DomainRule> {
        &self.domain_rules
    }

    pub fn ip_rules(&self) -> &[IpRule] {
        &self.ip_rules
    }

    fn matches_domain(&self, host: &str, port: u16, protocol: RouteProtocol) -> bool {
        self.domain_rules.iter().any(|(domain, rule)| {
            route_match::domain_rule_matches(host, port, protocol, domain, rule)
        })
    }

    fn matches_ip(&self, ip: IpAddr, port: u16, protocol: RouteProtocol) -> bool {
        self.ip_rules
            .iter()
            .any(|rule| route_match::ip_rule_matches(ip, port, protocol, rule))
    }
}

pub fn normalize_override_domain(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix("*.") {
        format!(".{rest}")
    } else {
        trimmed.to_string()
    }
}

#[derive(Clone)]
pub struct EasyConnectSession {
    inner: Arc<SessionInner>,
}

struct SessionStream {
    stream: VpnStream,
    _session: Arc<SessionInner>,
}

impl AsyncRead for SessionStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for SessionStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }
}

impl EasyConnectSession {
    pub fn new(
        client_ip: Ipv4Addr,
        resources: ResourceSet,
        resolver: SessionResolver,
        transport: TransportStack,
    ) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                client_ip,
                resources,
                resolver,
                transport,
                local_route_overrides: LocalRouteOverrides::default(),
                route_policy: RoutePolicy::default(),
                allow_all_routes: false,
                runtime: Arc::new(SessionRuntime::default()),
            }),
        }
    }

    pub(crate) fn with_runtime_resources(
        mut self,
        request_ip_tunnel: Option<smelly_tls::TunnelConnection>,
        keepalive: Option<KeepaliveHandle>,
    ) -> Self {
        Arc::make_mut(&mut self.inner).runtime =
            Arc::new(SessionRuntime::new(request_ip_tunnel, keepalive));
        self
    }

    pub fn client_ip(&self) -> Ipv4Addr {
        self.inner.client_ip
    }

    pub fn resources(&self) -> &ResourceSet {
        &self.inner.resources
    }

    pub fn local_route_overrides(&self) -> &LocalRouteOverrides {
        &self.inner.local_route_overrides
    }

    pub fn with_local_route_overrides(mut self, overrides: LocalRouteOverrides) -> Self {
        Arc::make_mut(&mut self.inner).local_route_overrides = overrides;
        self
    }

    pub fn with_route_policy(mut self, route_policy: RoutePolicy) -> Self {
        Arc::make_mut(&mut self.inner).route_policy = route_policy;
        self
    }

    pub fn with_allow_all_routes(mut self, allow_all_routes: bool) -> Self {
        Arc::make_mut(&mut self.inner).allow_all_routes = allow_all_routes;
        self
    }

    pub async fn resolve_icmp_target(
        &self,
        target: IcmpKeepAliveTarget,
    ) -> Result<Ipv4Addr, Error> {
        resolve_keepalive_target(&self.inner.resolver, &target)
            .await
            .map_err(Error::Resolve)
    }

    pub async fn icmp_ping_ip(&self, target: Ipv4Addr) -> Result<(), Error> {
        self.inner
            .transport
            .icmp_ping(target)
            .await
            .map_err(|err| Error::Transport(TransportError::from_io(err)))
    }

    pub async fn icmp_ping(&self, target: IcmpKeepAliveTarget) -> Result<(), Error> {
        let ip = self.resolve_icmp_target(target).await?;
        self.icmp_ping_ip(ip).await
    }

    pub async fn connect_tcp<T>(&self, target: T) -> Result<VpnStream, Error>
    where
        T: Into<TargetAddr>,
    {
        let target = target.into();
        let host = target.host().to_string();
        let port = target.port();
        let started = std::time::Instant::now();
        let route = match self.plan_tcp_connect((host.as_str(), port)).await {
            Ok(route) => route,
            Err(err) => {
                warn!(
                    target_host = %host,
                    target_port = port,
                    elapsed_ms = elapsed_ms(started),
                    error_kind = session_plan_error_kind(&err),
                    error = ?err,
                    "session tcp connect planning failed"
                );
                return Err(err);
            }
        };
        match route {
            RoutePlan::VpnResolved(addr) => {
                info!(
                    route_kind = "vpn",
                    target_host = %host,
                    target_port = port,
                    resolved_addr = %addr,
                    plan_elapsed_ms = elapsed_ms(started),
                    "session tcp connect planned"
                );
                let _connect_permit = self.inner.runtime.acquire_connect_permit().await;
                let transport_started = std::time::Instant::now();
                match self.inner.transport.connect(addr).await {
                    Ok(stream) => {
                        info!(
                            route_kind = "vpn",
                            target_host = %host,
                            target_port = port,
                            resolved_addr = %addr,
                            connect_elapsed_ms = elapsed_ms(transport_started),
                            total_elapsed_ms = elapsed_ms(started),
                            "session tcp connect established"
                        );
                        Ok(VpnStream::new(SessionStream {
                            stream,
                            _session: Arc::clone(&self.inner),
                        }))
                    }
                    Err(err) => {
                        let mapped = Error::Transport(TransportError::from_io(err));
                        warn!(
                            route_kind = "vpn",
                            target_host = %host,
                            target_port = port,
                            resolved_addr = %addr,
                            connect_elapsed_ms = elapsed_ms(transport_started),
                            total_elapsed_ms = elapsed_ms(started),
                            error_kind = session_transport_error_kind(&mapped),
                            error = ?mapped,
                            "session tcp connect failed"
                        );
                        Err(mapped)
                    }
                }
            }
            RoutePlan::Direct(addr) => {
                info!(
                    route_kind = "direct",
                    target_host = %host,
                    target_port = port,
                    resolved_addr = %addr,
                    plan_elapsed_ms = elapsed_ms(started),
                    "session tcp connect planned"
                );
                let transport_started = std::time::Instant::now();
                match TcpStream::connect(addr).await {
                    Ok(stream) => {
                        info!(
                            route_kind = "direct",
                            target_host = %host,
                            target_port = port,
                            resolved_addr = %addr,
                            connect_elapsed_ms = elapsed_ms(transport_started),
                            total_elapsed_ms = elapsed_ms(started),
                            "session tcp connect established"
                        );
                        Ok(VpnStream::new(stream))
                    }
                    Err(err) => {
                        let mapped = Error::Transport(TransportError::from_io(err));
                        warn!(
                            route_kind = "direct",
                            target_host = %host,
                            target_port = port,
                            resolved_addr = %addr,
                            connect_elapsed_ms = elapsed_ms(transport_started),
                            total_elapsed_ms = elapsed_ms(started),
                            error_kind = session_transport_error_kind(&mapped),
                            error = ?mapped,
                            "session tcp connect failed"
                        );
                        Err(mapped)
                    }
                }
            }
        }
    }

    pub async fn bind_udp(&self) -> Result<SessionUdpSocket, Error> {
        let socket = self
            .inner
            .transport
            .bind_udp()
            .await
            .map_err(|err| Error::Transport(TransportError::from_io(err)))?;
        Ok(SessionUdpSocket {
            session: self.clone(),
            socket,
        })
    }

    pub async fn start_http_proxy(&self, bind: SocketAddr) -> Result<ProxyHandle, Error> {
        crate::integration::http_proxy::start_http_proxy(self.clone(), bind)
            .await
            .map_err(|err| Error::Proxy(ProxyError::BindFailed(err.to_string())))
    }

    pub(crate) async fn reqwest_proxy(&self) -> Result<Arc<SessionReqwestProxy>, Error> {
        self.inner
            .runtime
            .shared_reqwest_proxy(|| async {
                self.start_http_proxy(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                    .await
            })
            .await
    }

    pub fn start_icmp_keepalive<T>(&self, target: T, interval: Duration) -> KeepaliveHandle
    where
        T: Into<IcmpKeepAliveTarget>,
    {
        self.start_icmp_keepalive_with_failure_handler(target, interval, || {})
    }

    /// 定期检查隧道，判定会话失效时调用 `on_failure`。
    ///
    /// 目标无响应或解析失败时，连续 [`KEEPALIVE_FAILURE_THRESHOLD`] 次才算失效，
    /// 期间收到过其他数据包则重新计数；隧道本身已关闭时立即算失效。
    pub fn start_icmp_keepalive_with_failure_handler<T, F>(
        &self,
        target: T,
        interval: Duration,
        on_failure: F,
    ) -> KeepaliveHandle
    where
        T: Into<IcmpKeepAliveTarget>,
        F: Fn() + Send + Sync + 'static,
    {
        let target = target.into();
        let transport = self.inner.transport.clone();
        let resolver = self.inner.resolver.clone();
        self.spawn_keepalive(interval, on_failure, move || {
            let (target, transport, resolver) =
                (target.clone(), transport.clone(), resolver.clone());
            async move {
                let ip = resolve_for_probe(&resolver, &target).await?;
                transport.icmp_ping(ip).await
            }
        })
    }

    /// 定期经隧道向目标发送 HTTP GET，判定会话失效时调用 `on_failure`。
    ///
    /// 收到任意状态码的响应都算成功，不跟随重定向；失效判定规则与
    /// [`Self::start_icmp_keepalive_with_failure_handler`] 相同。
    /// 请求始终走隧道，不受路由规则影响。
    pub fn start_http_keepalive_with_failure_handler<F>(
        &self,
        target: HttpKeepAliveTarget,
        interval: Duration,
        on_failure: F,
    ) -> KeepaliveHandle
    where
        F: Fn() + Send + Sync + 'static,
    {
        let host = IcmpKeepAliveTarget::from(target.host.as_str());
        let transport = self.inner.transport.clone();
        let resolver = self.inner.resolver.clone();
        self.spawn_keepalive(interval, on_failure, move || {
            let (host, target) = (host.clone(), target.clone());
            let (transport, resolver) = (transport.clone(), resolver.clone());
            async move {
                let ip = resolve_for_probe(&resolver, &host).await?;
                target
                    .get(&transport, SocketAddr::from((ip, target.port)))
                    .await
            }
        })
    }

    fn spawn_keepalive<F, P, Fut>(
        &self,
        interval: Duration,
        on_failure: F,
        probe: P,
    ) -> KeepaliveHandle
    where
        F: Fn() + Send + Sync + 'static,
        P: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<()>> + Send + 'static,
    {
        let transport = self.inner.transport.clone();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut failures = 0;
            let mut last_inbound = 0;
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    _ = async {
                        match transport.check_alive(probe(), &mut last_inbound).await {
                            Ok(()) => failures = 0,
                            Err(err) => {
                                failures += 1;
                                debug!(failures, error = %err, "session keepalive failed");
                                if err.kind() != io::ErrorKind::TimedOut
                                    || failures >= KEEPALIVE_FAILURE_THRESHOLD
                                {
                                    failures = 0;
                                    on_failure();
                                }
                            }
                        }
                        tokio::time::sleep(interval).await;
                    } => {}
                }
            }
        });
        KeepaliveHandle {
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        }
    }

    pub async fn reqwest_client(&self) -> Result<reqwest::Client, Error> {
        crate::integration::reqwest::build_client(self).await
    }

    pub async fn plan_tcp_connect<T>(&self, target: T) -> Result<RoutePlan, Error>
    where
        T: Into<TargetAddr>,
    {
        self.plan_route(target, RouteProtocol::Tcp).await
    }

    /// 规划 UDP 出口；`Direct` 需要调用方使用自己的直连 socket。
    pub async fn plan_udp_send<T>(&self, target: T) -> Result<RoutePlan, Error>
    where
        T: Into<TargetAddr>,
    {
        self.plan_route(target, RouteProtocol::Udp).await
    }

    async fn plan_route<T>(&self, target: T, protocol: RouteProtocol) -> Result<RoutePlan, Error>
    where
        T: Into<TargetAddr>,
    {
        let target = target.into();
        let host = target.host().to_string();
        let port = target.port();

        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return self.plan_ip_route(ip, port, protocol);
        }

        let ip = self
            .inner
            .resolver
            .resolve_for_vpn(&host)
            .await
            .map_err(Error::Resolve)?;
        self.plan_host_route(&host, ip, port, protocol)
    }

    fn plan_host_route(
        &self,
        host: &str,
        ip: IpAddr,
        port: u16,
        protocol: RouteProtocol,
    ) -> Result<RoutePlan, Error> {
        if self.inner.allow_all_routes || self.matches_any_resource(host, ip, port, protocol) {
            Ok(RoutePlan::VpnResolved(SocketAddr::new(ip, port)))
        } else {
            self.plan_direct_or_block(SocketAddr::new(ip, port))
        }
    }

    fn plan_ip_route(
        &self,
        ip: Ipv4Addr,
        port: u16,
        protocol: RouteProtocol,
    ) -> Result<RoutePlan, Error> {
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        if self.inner.allow_all_routes || self.matches_ip_resource(IpAddr::V4(ip), port, protocol) {
            Ok(RoutePlan::VpnResolved(addr))
        } else {
            self.plan_direct_or_block(addr)
        }
    }

    fn plan_direct_or_block(&self, addr: SocketAddr) -> Result<RoutePlan, Error> {
        match self.inner.route_policy {
            RoutePolicy::DirectNonResourceTargets => Ok(RoutePlan::Direct(addr)),
            RoutePolicy::RejectNonResourceTargets => {
                Err(Error::RouteDecision(RouteDecisionError::TargetNotAllowed))
            }
        }
    }

    async fn plan_socket_addr<T>(
        &self,
        target: T,
        protocol: RouteProtocol,
    ) -> Result<SocketAddr, Error>
    where
        T: Into<TargetAddr>,
    {
        let target = target.into();
        let host = target.host().to_string();
        let port = target.port();

        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return self.plan_ip(ip, port, protocol);
        }

        let ip = self
            .inner
            .resolver
            .resolve_for_vpn(&host)
            .await
            .map_err(Error::Resolve)?;

        if !self.inner.allow_all_routes && !self.matches_any_resource(&host, ip, port, protocol) {
            return Err(Error::RouteDecision(RouteDecisionError::TargetNotAllowed));
        }

        Ok(SocketAddr::new(ip, port))
    }

    fn plan_ip(
        &self,
        ip: Ipv4Addr,
        port: u16,
        protocol: RouteProtocol,
    ) -> Result<SocketAddr, Error> {
        if !self.inner.allow_all_routes && !self.matches_ip_resource(IpAddr::V4(ip), port, protocol)
        {
            return Err(Error::RouteDecision(RouteDecisionError::TargetNotAllowed));
        }

        Ok(SocketAddr::new(IpAddr::V4(ip), port))
    }

    /// Returns true if the given host (domain name) or resolved IP matches any known
    /// resource rule, including local overrides and server-issued resources.
    fn matches_any_resource(
        &self,
        host: &str,
        ip: IpAddr,
        port: u16,
        protocol: RouteProtocol,
    ) -> bool {
        self.inner.resources.matches_domain(host, port, protocol)
            || self
                .inner
                .local_route_overrides
                .matches_domain(host, port, protocol)
            || self.matches_ip_resource(ip, port, protocol)
    }

    /// Returns true if the given IP matches any known IP-based resource rule.
    fn matches_ip_resource(&self, ip: IpAddr, port: u16, protocol: RouteProtocol) -> bool {
        self.inner.resources.matches_ip(ip, port, protocol)
            || self
                .inner
                .local_route_overrides
                .matches_ip(ip, port, protocol)
    }
}

impl SessionUdpSocket {
    /// 仅通过 VPN 发送；非资源目标即使允许直连，也会返回路由拒绝。
    pub async fn send_to<T>(&self, data: &[u8], target: T) -> Result<usize, Error>
    where
        T: Into<TargetAddr>,
    {
        let addr = self
            .session
            .plan_socket_addr(target, RouteProtocol::Udp)
            .await?;
        self.socket
            .send_to(data, addr)
            .await
            .map_err(|err| Error::Transport(TransportError::from_io(err)))
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), Error> {
        self.socket
            .recv_from(buf)
            .await
            .map_err(|err| Error::Transport(TransportError::from_io(err)))
    }

    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.socket
            .local_addr()
            .map_err(|err| Error::Transport(TransportError::from_io(err)))
    }
}

fn session_plan_error_kind(err: &Error) -> &'static str {
    match err {
        Error::RouteDecision(RouteDecisionError::TargetNotAllowed) => "route_rejected",
        Error::Resolve(_) => "resolve_failed",
        Error::Transport(TransportError::ConnectTimedOut) => "transport_connect_timeout",
        Error::Transport(TransportError::ConnectFailed(_)) => "transport_connect_failed",
        Error::Transport(TransportError::ConnectionClosed) => "transport_connection_closed",
        _ => "plan_failed",
    }
}

fn session_transport_error_kind(err: &Error) -> &'static str {
    match err {
        Error::Transport(TransportError::ConnectTimedOut) => "transport_connect_timeout",
        Error::Transport(TransportError::ConnectFailed(_)) => "transport_connect_failed",
        Error::Transport(TransportError::ConnectionClosed) => "transport_connection_closed",
        _ => "transport_failed",
    }
}

async fn resolve_keepalive_target(
    resolver: &SessionResolver,
    target: &IcmpKeepAliveTarget,
) -> Result<Ipv4Addr, crate::error::ResolveError> {
    match target {
        IcmpKeepAliveTarget::Ip(ip) => Ok(*ip),
        IcmpKeepAliveTarget::Host(host) => match resolver.resolve_for_vpn(host).await? {
            IpAddr::V4(ip) => Ok(ip),
            IpAddr::V6(_) => Err(crate::error::ResolveError::NoRecordFound),
        },
    }
}

/// 解析保活目标；解析失败与目标无响应同等对待，不立即判定会话失效。
async fn resolve_for_probe(
    resolver: &SessionResolver,
    target: &IcmpKeepAliveTarget,
) -> io::Result<Ipv4Addr> {
    resolve_keepalive_target(resolver, target)
        .await
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("keepalive target unresolved: {err:?}"),
            )
        })
}

impl From<Ipv4Addr> for IcmpKeepAliveTarget {
    fn from(value: Ipv4Addr) -> Self {
        Self::Ip(value)
    }
}

impl From<String> for IcmpKeepAliveTarget {
    fn from(value: String) -> Self {
        match value.parse() {
            Ok(ip) => Self::Ip(ip),
            Err(_) => Self::Host(value),
        }
    }
}

impl From<&str> for IcmpKeepAliveTarget {
    fn from(value: &str) -> Self {
        value.to_string().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// 用固定的 ping 结果跑保活，返回一段时间内 ping 和判定失效的次数。
    async fn run_keepalive(
        ping_error: impl Fn(usize) -> Option<io::ErrorKind> + Send + Sync + 'static,
        inbound_per_ping: u64,
    ) -> (usize, usize) {
        let pings = Arc::new(AtomicUsize::new(0));
        let failures = Arc::new(AtomicUsize::new(0));
        let inbound = Arc::new(AtomicU64::new(0));
        let transport = TransportStack::new(|_| async { Err(io::Error::other("unused")) })
            .with_inbound_counter(Arc::clone(&inbound))
            .with_icmp_pinger({
                let pings = Arc::clone(&pings);
                move |_| {
                    inbound.fetch_add(inbound_per_ping, Ordering::Relaxed);
                    let error = ping_error(pings.fetch_add(1, Ordering::Relaxed));
                    async move { error.map_or(Ok(()), |kind| Err(kind.into())) }
                }
            });
        let session = EasyConnectSession::new(
            Ipv4Addr::LOCALHOST,
            ResourceSet::default(),
            SessionResolver::new(HashMap::new(), None, HashMap::new()),
            transport,
        );
        let handle = session.start_icmp_keepalive_with_failure_handler(
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(10),
            {
                let failures = Arc::clone(&failures);
                move || {
                    failures.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
        // 0、10、20、30、40 秒各检查一次。
        tokio::time::sleep(Duration::from_secs(45)).await;
        handle.shutdown().await.unwrap();
        (
            pings.load(Ordering::Relaxed),
            failures.load(Ordering::Relaxed),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_tolerates_scattered_ping_timeouts() {
        let result = run_keepalive(|n| (n != 2).then_some(io::ErrorKind::TimedOut), 0).await;
        assert_eq!(result, (5, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_fails_after_consecutive_timeouts_on_silent_tunnel() {
        let result = run_keepalive(|_| Some(io::ErrorKind::TimedOut), 0).await;
        assert_eq!(result, (5, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_ignores_silent_target_while_tunnel_receives_packets() {
        let result = run_keepalive(|_| Some(io::ErrorKind::TimedOut), 1).await;
        assert_eq!(result, (5, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_reports_closed_tunnel_immediately() {
        let result = run_keepalive(|_| Some(io::ErrorKind::BrokenPipe), 1).await;
        assert_eq!(result, (5, 5));
    }

    /// 用固定的服务端行为跑 HTTP 保活，返回收到的请求和判定失效的次数。
    async fn run_http_keepalive(
        interval: Duration,
        connect_error: Option<io::ErrorKind>,
        response: &'static [u8],
    ) -> (Vec<(String, String)>, usize) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failures = Arc::new(AtomicUsize::new(0));
        let transport = TransportStack::new({
            let requests = Arc::clone(&requests);
            move |target| {
                let requests = Arc::clone(&requests);
                async move {
                    if let Some(kind) = connect_error {
                        return Err(kind.into());
                    }
                    let (client, mut server) = tokio::io::duplex(4096);
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            request.push(server.read_u8().await.unwrap());
                        }
                        requests.lock().unwrap().push((
                            format!("{}:{}", target.host(), target.port()),
                            String::from_utf8(request).unwrap(),
                        ));
                        if response.is_empty() {
                            // 接受连接但始终不回应。
                            std::future::pending::<()>().await;
                        }
                        server.write_all(response).await.unwrap();
                    });
                    Ok(VpnStream::new(client))
                }
            }
        });
        // 默认路由策略会把该目标判为直连，保活仍必须走隧道。
        let session = EasyConnectSession::new(
            Ipv4Addr::LOCALHOST,
            ResourceSet::default(),
            SessionResolver::new(
                HashMap::new(),
                None,
                HashMap::from([("keep.test".to_string(), "192.0.2.1".parse().unwrap())]),
            ),
            transport,
        );
        let handle = session.start_http_keepalive_with_failure_handler(
            "keep.test:8080/ping?a=1".parse().unwrap(),
            interval,
            {
                let failures = Arc::clone(&failures);
                move || {
                    failures.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
        tokio::time::sleep(Duration::from_secs(45)).await;
        handle.shutdown().await.unwrap();
        let requests = requests.lock().unwrap().clone();
        (requests, failures.load(Ordering::Relaxed))
    }

    #[tokio::test(start_paused = true)]
    async fn http_keepalive_sends_get_through_tunnel_at_interval() {
        let response = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
        let (requests, failures) =
            run_http_keepalive(Duration::from_secs(10), None, response).await;
        assert_eq!((requests.len(), failures), (5, 0));
        let (addr, request) = &requests[0];
        assert_eq!(addr, "192.0.2.1:8080");
        assert!(request.starts_with("GET /ping?a=1 HTTP/1.1\r\nHost: keep.test:8080\r\n"));

        let (requests, _) = run_http_keepalive(Duration::from_secs(20), None, response).await;
        assert_eq!(requests.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn http_keepalive_tolerates_brief_silence_then_fails() {
        // 每次等 10 秒超时再隔 7 秒：0、17、34 秒发出请求，44 秒时第三次超时。
        let (requests, failures) = run_http_keepalive(Duration::from_secs(7), None, b"").await;
        assert_eq!((requests.len(), failures), (3, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn http_keepalive_distinguishes_refused_target_from_closed_tunnel() {
        let interval = Duration::from_secs(10);
        let refused = Some(io::ErrorKind::ConnectionAborted);
        assert_eq!(run_http_keepalive(interval, refused, b"").await.1, 1);
        let closed = Some(io::ErrorKind::UnexpectedEof);
        assert_eq!(run_http_keepalive(interval, closed, b"").await.1, 5);
    }

    #[test]
    fn http_keepalive_target_parsing() {
        for value in ["keep.test", "http://keep.test/", " keep.test:80 "] {
            assert_eq!(
                value.parse::<HttpKeepAliveTarget>().unwrap(),
                "http://keep.test:80/".parse().unwrap()
            );
        }
        for value in ["", "https://keep.test/", "[::1]:80", "keep.test:99999"] {
            assert!(value.parse::<HttpKeepAliveTarget>().is_err(), "{value}");
        }
    }

    #[tokio::test]
    async fn vpn_stream_keeps_session_alive() {
        let marker = Arc::new(());
        let weak = Arc::downgrade(&marker);
        let transport = TransportStack::new(move |_| {
            let marker = Arc::clone(&marker);
            async move {
                let _marker = marker;
                let (stream, _) = tokio::io::duplex(16);
                Ok(VpnStream::new(stream))
            }
        });
        let session = EasyConnectSession::new(
            Ipv4Addr::LOCALHOST,
            ResourceSet::default(),
            SessionResolver::new(HashMap::new(), None, HashMap::new()),
            transport,
        )
        .with_allow_all_routes(true);

        let stream = session.connect_tcp(("192.0.2.1", 80_u16)).await.unwrap();
        drop(session);
        assert!(weak.upgrade().is_some());
        drop(stream);
        assert!(weak.upgrade().is_none());
    }
}
