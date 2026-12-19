use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::pool::PoolSummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyProtocol {
    Http,
    Socks5,
}

#[derive(Clone, Default)]
pub struct RuntimeStats {
    http: ProtocolStats,
    socks5: ProtocolStats,
    consecutive_connect_failures: Arc<AtomicU64>,
    http_tunnels_active: Arc<AtomicU64>,
    listener_accept_errors: Arc<Mutex<HashMap<(ProxyProtocol, i32), u64>>>,
}

impl RuntimeStats {
    pub fn open_connection(&self, protocol: ProxyProtocol) -> ConnectionGuard {
        self.protocol_stats(protocol).open_connection()
    }

    /// 占用一个监听器并发名额，连接任务结束时释放。
    pub fn enter_in_flight(&self, protocol: ProxyProtocol) -> GaugeGuard {
        self.protocol_stats(protocol).enter_in_flight()
    }

    /// 标记一个已建立的 HTTP CONNECT 隧道，隧道任务结束时释放。
    pub fn open_http_tunnel(&self) -> GaugeGuard {
        GaugeGuard::acquire(&self.http_tunnels_active)
    }

    pub fn record_listener_accept_error(&self, protocol: ProxyProtocol, err: &io::Error) {
        let errno = err.raw_os_error().unwrap_or(-1);
        let mut errors = self
            .listener_accept_errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *errors.entry((protocol, errno)).or_default() += 1;
    }

    fn listener_accept_error_snapshot(&self) -> Vec<ListenerAcceptErrorSnapshot> {
        let mut errors: Vec<_> = self
            .listener_accept_errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(&(protocol, errno), &count)| ListenerAcceptErrorSnapshot {
                protocol: protocol_label(protocol),
                errno,
                count,
            })
            .collect();
        errors.sort_by_key(|error| (error.protocol, error.errno));
        errors
    }

    pub fn snapshot(&self, mut pool: PoolSummary) -> RuntimeSnapshot {
        let http = self.http.snapshot();
        let socks5 = self.socks5.snapshot();
        let total = ProtocolStatsSnapshot {
            current_connections: http.current_connections + socks5.current_connections,
            total_connections: http.total_connections + socks5.total_connections,
            client_to_upstream_bytes: http.client_to_upstream_bytes
                + socks5.client_to_upstream_bytes,
            upstream_to_client_bytes: http.upstream_to_client_bytes
                + socks5.upstream_to_client_bytes,
            service_unavailable_no_ready_session: http.service_unavailable_no_ready_session
                + socks5.service_unavailable_no_ready_session,
            service_unavailable_over_capacity: http.service_unavailable_over_capacity
                + socks5.service_unavailable_over_capacity,
            in_flight_connections: http.in_flight_connections + socks5.in_flight_connections,
        };
        let status = self.effective_status(pool.status);
        pool.status = status;
        RuntimeSnapshot {
            status,
            pool,
            total,
            http,
            socks5,
            http_tunnels_active: self.http_tunnels_active.load(Ordering::Relaxed),
            listener_accept_errors: self.listener_accept_error_snapshot(),
        }
    }

    pub fn record_connect_success(&self) {
        self.consecutive_connect_failures
            .store(0, Ordering::Relaxed);
    }

    pub fn record_connect_failure(&self) {
        self.consecutive_connect_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_service_unavailable_no_ready_session(&self, protocol: ProxyProtocol) {
        self.protocol_stats(protocol)
            .service_unavailable_no_ready_session
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_service_unavailable_over_capacity(&self, protocol: ProxyProtocol) {
        self.protocol_stats(protocol)
            .service_unavailable_over_capacity
            .fetch_add(1, Ordering::Relaxed);
    }

    fn protocol_stats(&self, protocol: ProxyProtocol) -> &ProtocolStats {
        match protocol {
            ProxyProtocol::Http => &self.http,
            ProxyProtocol::Socks5 => &self.socks5,
        }
    }

    pub fn effective_status(
        &self,
        pool_status: crate::pool::PoolHealthStatus,
    ) -> crate::pool::PoolHealthStatus {
        if matches!(pool_status, crate::pool::PoolHealthStatus::Healthy)
            && self.consecutive_connect_failures.load(Ordering::Relaxed) > 0
        {
            crate::pool::PoolHealthStatus::Recovering
        } else {
            pool_status
        }
    }
}

#[derive(Clone, Default)]
struct ProtocolStats {
    current_connections: Arc<AtomicU64>,
    total_connections: Arc<AtomicU64>,
    client_to_upstream_bytes: Arc<AtomicU64>,
    upstream_to_client_bytes: Arc<AtomicU64>,
    service_unavailable_no_ready_session: Arc<AtomicU64>,
    service_unavailable_over_capacity: Arc<AtomicU64>,
    in_flight_connections: Arc<AtomicU64>,
}

impl ProtocolStats {
    fn open_connection(&self) -> ConnectionGuard {
        self.total_connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard {
            _current: GaugeGuard::acquire(&self.current_connections),
            stats: self.clone(),
        }
    }

    fn enter_in_flight(&self) -> GaugeGuard {
        GaugeGuard::acquire(&self.in_flight_connections)
    }

    fn snapshot(&self) -> ProtocolStatsSnapshot {
        ProtocolStatsSnapshot {
            current_connections: self.current_connections.load(Ordering::Relaxed),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            client_to_upstream_bytes: self.client_to_upstream_bytes.load(Ordering::Relaxed),
            upstream_to_client_bytes: self.upstream_to_client_bytes.load(Ordering::Relaxed),
            service_unavailable_no_ready_session: self
                .service_unavailable_no_ready_session
                .load(Ordering::Relaxed),
            service_unavailable_over_capacity: self
                .service_unavailable_over_capacity
                .load(Ordering::Relaxed),
            in_flight_connections: self.in_flight_connections.load(Ordering::Relaxed),
        }
    }
}

pub struct ConnectionGuard {
    /// 仅用于在释放时递减当前连接数。
    _current: GaugeGuard,
    stats: ProtocolStats,
}

impl ConnectionGuard {
    pub fn add_client_to_upstream_bytes(&self, bytes: u64) {
        self.stats
            .client_to_upstream_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_upstream_to_client_bytes(&self, bytes: u64) {
        self.stats
            .upstream_to_client_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }
}

/// 计数式 gauge 的占用凭证：创建时加一，释放时减一。
pub struct GaugeGuard {
    counter: Arc<AtomicU64>,
}

impl GaugeGuard {
    fn acquire(counter: &Arc<AtomicU64>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self {
            counter: counter.clone(),
        }
    }
}

impl Drop for GaugeGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProtocolStatsSnapshot {
    pub current_connections: u64,
    pub total_connections: u64,
    pub in_flight_connections: u64,
    pub client_to_upstream_bytes: u64,
    pub upstream_to_client_bytes: u64,
    pub service_unavailable_no_ready_session: u64,
    pub service_unavailable_over_capacity: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListenerAcceptErrorSnapshot {
    pub protocol: &'static str,
    pub errno: i32,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSnapshot {
    pub status: crate::pool::PoolHealthStatus,
    pub pool: PoolSummary,
    pub total: ProtocolStatsSnapshot,
    pub http: ProtocolStatsSnapshot,
    pub socks5: ProtocolStatsSnapshot,
    pub http_tunnels_active: u64,
    pub listener_accept_errors: Vec<ListenerAcceptErrorSnapshot>,
}

fn protocol_label(protocol: ProxyProtocol) -> &'static str {
    match protocol {
        ProxyProtocol::Http => "http",
        ProxyProtocol::Socks5 => "socks5",
    }
}
