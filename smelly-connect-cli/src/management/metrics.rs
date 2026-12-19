use std::fmt::Display;
use std::fmt::Write;

use crate::runtime::RuntimeSnapshot;

#[cfg(target_os = "linux")]
use super::fd;

pub(super) const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// 渲染 Prometheus 文本格式。标签值只有预先定义的 ASCII 字面量和整数 errno，不需要转义。
pub(super) fn render(snapshot: &RuntimeSnapshot) -> String {
    let mut out = String::with_capacity(4096);

    #[cfg(target_os = "linux")]
    render_open_fds(&mut out);

    let protocols = [("http", &snapshot.http), ("socks5", &snapshot.socks5)];

    family(
        &mut out,
        "smelly_connections_in_flight",
        "gauge",
        "Accepted proxy connections currently holding a listener concurrency slot.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_connections_in_flight",
            &[("protocol", protocol)],
            stats.in_flight_connections,
        );
    }

    family(
        &mut out,
        "smelly_http_tunnels_active",
        "gauge",
        "Established HTTP CONNECT tunnels still relaying.",
    );
    sample(
        &mut out,
        "smelly_http_tunnels_active",
        &[],
        snapshot.http_tunnels_active,
    );

    family(
        &mut out,
        "smelly_listener_accept_errors_total",
        "counter",
        "Listener accept failures by protocol and errno (24 EMFILE, 23 ENFILE).",
    );
    for error in &snapshot.listener_accept_errors {
        sample(
            &mut out,
            "smelly_listener_accept_errors_total",
            &[
                ("protocol", error.protocol),
                ("errno", &error.errno.to_string()),
            ],
            error.count,
        );
    }

    family(
        &mut out,
        "smelly_over_capacity_rejects_total",
        "counter",
        "Connections rejected with 503 because the listener concurrency limit was reached.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_over_capacity_rejects_total",
            &[("protocol", protocol)],
            stats.service_unavailable_over_capacity,
        );
    }

    family(
        &mut out,
        "smelly_service_unavailable_no_ready_session_total",
        "counter",
        "Requests rejected with 503 because no session was ready.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_service_unavailable_no_ready_session_total",
            &[("protocol", protocol)],
            stats.service_unavailable_no_ready_session,
        );
    }

    family(
        &mut out,
        "smelly_pool_accounts",
        "gauge",
        "Pool accounts by state.",
    );
    let pool = &snapshot.pool;
    for (state, count) in [
        ("idle", pool.idle_nodes),
        ("connecting", pool.connecting_nodes),
        ("active", pool.active_nodes),
        ("dead", pool.dead_nodes),
        ("disabled", pool.disabled_nodes),
    ] {
        sample(
            &mut out,
            "smelly_pool_accounts",
            &[("state", state)],
            count as u64,
        );
    }

    family(
        &mut out,
        "smelly_pool_reconnections_total",
        "counter",
        "Session reconnections since start.",
    );
    sample(
        &mut out,
        "smelly_pool_reconnections_total",
        &[],
        pool.total_reconnections,
    );

    family(
        &mut out,
        "smelly_connections_current",
        "gauge",
        "Client connections currently relaying with an upstream.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_connections_current",
            &[("protocol", protocol)],
            stats.current_connections,
        );
    }

    family(
        &mut out,
        "smelly_connections_total",
        "counter",
        "Client connections routed to an upstream since start.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_connections_total",
            &[("protocol", protocol)],
            stats.total_connections,
        );
    }

    family(
        &mut out,
        "smelly_client_to_upstream_bytes_total",
        "counter",
        "Bytes relayed from clients to upstreams.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_client_to_upstream_bytes_total",
            &[("protocol", protocol)],
            stats.client_to_upstream_bytes,
        );
    }

    family(
        &mut out,
        "smelly_upstream_to_client_bytes_total",
        "counter",
        "Bytes relayed from upstreams to clients.",
    );
    for (protocol, stats) in protocols {
        sample(
            &mut out,
            "smelly_upstream_to_client_bytes_total",
            &[("protocol", protocol)],
            stats.upstream_to_client_bytes,
        );
    }

    out
}

#[cfg(target_os = "linux")]
fn render_open_fds(out: &mut String) {
    let counts = match fd::scan_open_fds() {
        Ok(counts) => counts,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "open fd scan failed; /proc must be mounted to export smelly_open_fds"
            );
            return;
        }
    };
    family(
        out,
        "smelly_open_fds",
        "gauge",
        "Open file descriptors grouped by /proc/self/fd link target.",
    );
    for (kind, count) in [
        ("socket", counts.socket),
        ("pipe", counts.pipe),
        ("anon", counts.anon),
        ("other", counts.other),
    ] {
        sample(out, "smelly_open_fds", &[("type", kind)], count);
    }
}

fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn sample(out: &mut String, name: &str, labels: &[(&str, &str)], value: impl Display) {
    let _ = write!(out, "{name}");
    if !labels.is_empty() {
        out.push('{');
        for (index, (label, value)) in labels.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(out, "{label}=\"{value}\"");
        }
        out.push('}');
    }
    let _ = writeln!(out, " {value}");
}
