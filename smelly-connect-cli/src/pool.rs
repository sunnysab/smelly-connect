use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use smelly_connect::domain::route_policy::RoutePolicy;
use smelly_connect::session::normalize_override_domain;
use smelly_connect::{
    CaptchaError, CaptchaHandler, EasyConnectConfig, LocalRouteOverrides, Session,
};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::config::{AccountConfig, AppConfig, RoutingDefaultAction};

mod maintenance;
mod selection;
mod snapshot;
mod state;

use maintenance::PoolMaintenance;
use selection::next_selectable_index;
pub use snapshot::{
    AccountNodeSnapshot, AccountRoutesSnapshot, PoolHealthStatus, PoolSnapshot, PoolSummary,
    RoutesSnapshot,
};
use snapshot::{build_local_route_set_snapshot, build_route_set_snapshot};
use state::{build_pool_summary, state_label};

#[derive(Clone)]
pub struct PooledSession {
    account_name: String,
    session: Option<Session>,
    // Held solely for its Drop side-effect: dropping this stops the ICMP keepalive task.
    _keepalive: Option<Arc<std::sync::Mutex<smelly_connect::KeepaliveHandle>>>,
}

impl PooledSession {
    pub fn account_name(&self) -> &str {
        &self.account_name
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }
}

impl std::fmt::Debug for PooledSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledSession")
            .field("account_name", &self.account_name)
            .field("has_session", &self.session.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub enum AccountState {
    Idle,
    Connecting,
    Active(Box<PooledSession>),
    Dead,
    Disabled,
}

#[derive(Clone)]
struct AccountNode {
    account: AccountConfig,
    state: AccountState,
    backoff: Duration,
    backoff_until: Option<Instant>,
    last_attempt: Option<Instant>,
}

struct PoolState {
    nodes: Vec<AccountNode>,
    cursor: usize,
    total_reconnections: u64,
    // 网关满员时，下一次允许登录的时间；为空表示没有满员。
    capacity_retry_at: Option<Instant>,
    notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub(crate) struct PoolConfig {
    healthcheck_interval: Duration,
    connect_timeout: Duration,
    local_route_overrides: LocalRouteOverrides,
    route_policy: RoutePolicy,
    allow_all_routes: bool,
    keepalive_target: Option<String>,
    server: String,
    server_cert_policy: smelly_connect::ServerCertPolicy,
    min_pool_size: usize,
    backoff_base: Duration,
    backoff_max: Duration,
    #[cfg(test)]
    test_connect: Option<TestConnect>,
}

#[cfg(test)]
type TestConnect = Arc<dyn Fn(&str) -> Result<Session, PoolError> + Send + Sync>;

pub struct SessionPool {
    inner: Arc<Mutex<PoolState>>,
    maintenance: Arc<PoolMaintenance>,
    // 满员状态变化时唤醒维护任务，不等下一次定期维护。
    maintenance_wake: Arc<tokio::sync::Notify>,
    user_refs: Arc<AtomicUsize>,
    counts_for_shutdown: bool,
    config: PoolConfig,
}

impl Clone for SessionPool {
    fn clone(&self) -> Self {
        self.clone_with_refcount(true)
    }
}

impl Drop for SessionPool {
    fn drop(&mut self) {
        if self.counts_for_shutdown && self.user_refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.maintenance.abort();
        }
    }
}

const DEFAULT_SESSION_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const ACQUIRE_NOTIFY_TIMEOUT: Duration = Duration::from_millis(200);
/// 网关满员时，全池每隔多久用一个账号试探一次。
const CAPACITY_RETRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    Message(String),
    SessionConnectFailed(smelly_connect::Error),
    /// No node is available to serve the request (all are Dead/Connecting/Disabled/Idle).
    NoReadyNode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolStartupMode {
    RequireReady,
    AllowEmpty,
}

impl PoolError {
    fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    fn session_connect_failed(error: smelly_connect::Error) -> Self {
        Self::SessionConnectFailed(error)
    }

    pub fn underlying_error(&self) -> Option<&smelly_connect::Error> {
        match self {
            Self::SessionConnectFailed(error) => Some(error),
            Self::Message(_) | Self::NoReadyNode => None,
        }
    }
}

impl Display for PoolError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::SessionConnectFailed(error) => {
                write!(f, "pool session connect failed: {error}")
            }
            Self::NoReadyNode => f.write_str("no ready node available"),
        }
    }
}

impl std::error::Error for PoolError {}

impl SessionPool {
    fn clone_with_refcount(&self, counts_for_shutdown: bool) -> Self {
        if counts_for_shutdown {
            self.user_refs.fetch_add(1, Ordering::Relaxed);
        }
        Self {
            inner: Arc::clone(&self.inner),
            maintenance: Arc::clone(&self.maintenance),
            maintenance_wake: Arc::clone(&self.maintenance_wake),
            user_refs: Arc::clone(&self.user_refs),
            counts_for_shutdown,
            config: self.config.clone(),
        }
    }

    pub async fn from_config_allow_empty(cfg: &AppConfig) -> Result<Self, PoolError> {
        Self::from_config_with_startup_mode(cfg, PoolStartupMode::AllowEmpty).await
    }

    pub async fn from_config(cfg: &AppConfig) -> Result<Self, PoolError> {
        Self::from_config_with_startup_mode(cfg, PoolStartupMode::RequireReady).await
    }

    async fn from_config_with_startup_mode(
        cfg: &AppConfig,
        startup_mode: PoolStartupMode,
    ) -> Result<Self, PoolError> {
        if cfg.pool.backoff_base_secs == 0 || cfg.pool.backoff_max_secs == 0 {
            return Err(PoolError::new(
                "pool backoff values must be greater than zero",
            ));
        }
        let server_cert_policy = cfg
            .server_cert_policy()
            .map_err(|err| PoolError::new(err.to_string()))?;
        tracing::info!(
            accounts = cfg.accounts.len(),
            min_pool_size = cfg.pool.min_pool_size,
            "pool startup"
        );
        let nodes: Vec<AccountNode> = cfg
            .accounts
            .iter()
            .map(|account| AccountNode {
                account: account.clone(),
                state: AccountState::Idle,
                backoff: Duration::from_secs(cfg.pool.backoff_base_secs),
                backoff_until: None,
                last_attempt: None,
            })
            .collect();

        let keepalive_target = cfg.icmp_keepalive_target().map(str::to_owned);
        let config = PoolConfig {
            healthcheck_interval: Duration::from_secs(cfg.pool.healthcheck_interval_secs.max(1)),
            connect_timeout: cfg.session_connect_timeout(),
            local_route_overrides: build_local_route_overrides(&cfg.routing)?,
            route_policy: route_policy_from_default_action(cfg.routing.default_action),
            allow_all_routes: cfg.routing.allow_all,
            keepalive_target,
            server: cfg.vpn.server.clone(),
            server_cert_policy,
            min_pool_size: cfg.pool.min_pool_size,
            backoff_base: Duration::from_secs(cfg.pool.backoff_base_secs),
            backoff_max: Duration::from_secs(cfg.pool.backoff_max_secs),
            #[cfg(test)]
            test_connect: None,
        };
        let pool = Self {
            inner: Arc::new(Mutex::new(PoolState {
                nodes,
                cursor: 0,
                total_reconnections: 0,
                capacity_retry_at: None,
                notify: Arc::new(tokio::sync::Notify::new()),
            })),
            maintenance: PoolMaintenance::new_shared(),
            maintenance_wake: Arc::new(tokio::sync::Notify::new()),
            user_refs: Arc::new(AtomicUsize::new(1)),
            counts_for_shutdown: true,
            config,
        };

        // Retry connecting until we hit min_pool_size or exhaust Idle nodes.
        // Each maintenance_tick spawns connect tasks for the deficit, but a
        // failed connect marks the node Dead – without a retry loop the pool
        // would give up after the first batch of failures.
        loop {
            let join_handles = pool.maintenance_tick().await;
            if join_handles.is_empty() {
                break;
            }
            for h in join_handles {
                let _ = tokio::time::timeout(Duration::from_secs(30), h).await;
            }
            let state = pool.inner.lock().await;
            if pool.active_count_locked(&state) >= cfg.pool.min_pool_size {
                break;
            }
        }
        let active = {
            let state = pool.inner.lock().await;
            pool.active_count_locked(&state)
        };
        tracing::info!(
            accounts = cfg.accounts.len(),
            min_pool_size = cfg.pool.min_pool_size,
            active,
            "pool startup summary"
        );
        if active == 0 {
            match startup_mode {
                PoolStartupMode::RequireReady => {
                    tracing::error!("no active session after startup");
                    return Err(PoolError::new("no active session after startup"));
                }
                PoolStartupMode::AllowEmpty => {
                    tracing::warn!("starting with no active session after startup");
                }
            }
        }
        pool.spawn_background_maintenance_task();
        Ok(pool)
    }

    fn active_count_locked(&self, state: &PoolState) -> usize {
        state
            .nodes
            .iter()
            .filter(|node| matches!(node.state, AccountState::Active(_)))
            .count()
    }

    pub async fn ready_count(&self) -> usize {
        let state = self.inner.lock().await;
        self.active_count_locked(&state)
    }

    pub async fn snapshot(&self) -> PoolSnapshot {
        let state = self.inner.lock().await;
        let summary = build_pool_summary(&state);
        let nodes = state
            .nodes
            .iter()
            .map(|node| AccountNodeSnapshot {
                name: node.account.name.clone(),
                state: state_label(&node.state).to_ascii_lowercase(),
            })
            .collect();

        PoolSnapshot { summary, nodes }
    }

    pub async fn summary(&self) -> PoolSummary {
        let state = self.inner.lock().await;
        build_pool_summary(&state)
    }

    pub async fn shutdown(&self) {
        self.maintenance.shutdown().await;
    }

    pub async fn routes_snapshot(&self) -> RoutesSnapshot {
        let state = self.inner.lock().await;
        let mut nodes = Vec::with_capacity(state.nodes.len());

        for node in &state.nodes {
            let routes = match &node.state {
                AccountState::Active(session) => session.session().map(build_route_set_snapshot),
                _ => None,
            };
            let local_routes = match &node.state {
                AccountState::Active(session) => session
                    .session()
                    .map(build_local_route_set_snapshot)
                    .filter(|routes| {
                        !routes.domain_rules.is_empty()
                            || !routes.ip_rules.is_empty()
                            || !routes.static_dns.is_empty()
                    }),
                _ => None,
            };
            nodes.push(AccountRoutesSnapshot {
                name: node.account.name.clone(),
                state: state_label(&node.state).to_ascii_lowercase(),
                routes,
                local_routes,
            });
        }

        RoutesSnapshot {
            total_nodes: nodes.len(),
            nodes,
        }
    }

    /// Unified failure reporter: mark an Active node as Dead with doubled backoff.
    pub async fn report_failure(&self, account_name: &str) {
        let mut state = self.inner.lock().await;
        if let Some(node) = state.nodes.iter_mut().find(|node| {
            node.account.name == account_name && matches!(node.state, AccountState::Active(_))
        }) {
            self.mark_node_dead(node);
        }
    }

    fn mark_node_dead(&self, node: &mut AccountNode) {
        node.backoff = state::next_backoff(node.backoff, self.config.backoff_max);
        node.backoff_until = Some(Instant::now() + node.backoff);
        node.state = AccountState::Dead;
        tracing::warn!(
            account = %node.account.name,
            backoff_secs = node.backoff.as_secs(),
            "active session marked dead"
        );
    }

    fn spawn_background_maintenance_task(&self) {
        let interval = self.config.healthcheck_interval;
        let pool = self.clone_with_refcount(false);
        let mut shutdown = self.maintenance.subscribe();
        self.maintenance.install(tokio::spawn(async move {
            if *shutdown.borrow() {
                return;
            }
            let mut next_regular = Instant::now() + interval;
            loop {
                let next_tick = pool
                    .capacity_retry_due()
                    .await
                    .map_or(next_regular, |retry_at| retry_at.min(next_regular));
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    _ = pool.maintenance_wake.notified() => {
                        pool.maintenance_tick().await;
                    }
                    _ = tokio::time::sleep_until(next_tick) => {
                        if next_tick == next_regular {
                            next_regular = Instant::now() + interval;
                        }
                        pool.maintenance_tick().await;
                    }
                }
            }
        }));
    }

    fn build_keepalive_handle(
        &self,
        account_name: &str,
        session: &Session,
    ) -> Option<Arc<std::sync::Mutex<smelly_connect::KeepaliveHandle>>> {
        let target = self.config.keepalive_target.clone()?;
        let pool = self.clone_with_refcount(false);
        let account_name = account_name.to_string();
        Some(Arc::new(std::sync::Mutex::new(
            session.start_icmp_keepalive_with_failure_handler(
                target,
                DEFAULT_SESSION_KEEPALIVE_INTERVAL,
                move || {
                    let pool = pool.clone_with_refcount(false);
                    let account_name = account_name.clone();
                    tokio::spawn(async move {
                        pool.report_failure(&account_name).await;
                    });
                },
            ),
        )))
    }

    fn wrap_live_session(&self, account_name: String, session: Session) -> PooledSession {
        let keepalive = self.build_keepalive_handle(&account_name, &session);
        PooledSession {
            account_name,
            session: Some(session),
            _keepalive: keepalive,
        }
    }

    /// Acquire a healthy session. Returns immediately with round-robin from Active pool,
    /// or waits briefly if nodes are connecting, or returns NoReadyNode.
    pub async fn acquire(&self) -> Result<PooledSession, PoolError> {
        // Fast path: round-robin from Active nodes
        {
            let mut state = self.inner.lock().await;
            let idx = next_selectable_index(&mut state, |node| {
                matches!(node.state, AccountState::Active(_))
            });
            if let Some(AccountState::Active(session)) = idx.map(|i| &state.nodes[i].state) {
                return Ok(session.as_ref().clone());
            }
        }

        // Slow path: if any node is Connecting, wait briefly for Notify
        let has_connecting = {
            let state = self.inner.lock().await;
            state
                .nodes
                .iter()
                .any(|node| matches!(node.state, AccountState::Connecting))
        };
        if has_connecting {
            let notify = {
                let state = self.inner.lock().await;
                Arc::clone(&state.notify)
            };
            let notified = notify.notified();
            tokio::select! {
                _ = notified => {
                    let mut state = self.inner.lock().await;
                    let idx = next_selectable_index(&mut state, |node| {
                        matches!(node.state, AccountState::Active(_))
                    });
                    if let Some(AccountState::Active(session)) = idx.map(|i| &state.nodes[i].state) {
                        return Ok(session.as_ref().clone());
                    }
                }
                _ = tokio::time::sleep(ACQUIRE_NOTIFY_TIMEOUT) => {}
            }
        }

        Err(PoolError::NoReadyNode)
    }

    /// Single maintenance tick. Called periodically and on startup.
    /// Returns JoinHandles for Phase 2 connect tasks so callers may await them.
    async fn maintenance_tick(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let now = Instant::now();

        // Phase 1: time progression
        {
            let mut state = self.inner.lock().await;
            for node in &mut state.nodes {
                match node.state {
                    AccountState::Dead if node.backoff_until.is_some_and(|until| now >= until) => {
                        node.state = AccountState::Idle;
                        node.backoff_until = None;
                        tracing::info!(
                            account = %node.account.name,
                            "dead -> idle after backoff"
                        );
                    }
                    AccountState::Connecting
                        if node.backoff_until.is_some_and(|until| now >= until) =>
                    {
                        node.backoff = state::next_backoff(node.backoff, self.config.backoff_max);
                        node.backoff_until = Some(now + node.backoff);
                        node.state = AccountState::Dead;
                        tracing::warn!(
                            account = %node.account.name,
                            backoff_secs = node.backoff.as_secs(),
                            "connecting timed out, -> dead"
                        );
                    }
                    _ => {}
                }
            }
        }

        // Phase 2: fill deficit
        let deadline = now + self.config.connect_timeout;
        let accounts = {
            let mut state = self.inner.lock().await;
            self.claim_accounts_locked(&mut state, now, deadline)
        };
        let mut handles = Vec::new();
        for account in accounts {
            let pool = self.clone_with_refcount(false);
            let mut shutdown = self.maintenance.subscribe();
            handles.push(tokio::spawn(async move {
                if *shutdown.borrow() {
                    return;
                }
                tokio::select! {
                    _ = shutdown.changed() => {}
                    _ = pool.recover_account_session(&account, deadline) => {}
                }
            }));
        }

        handles
    }

    fn deficit_locked(&self, state: &PoolState) -> usize {
        let occupied = state
            .nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.state,
                    AccountState::Active(_) | AccountState::Connecting
                )
            })
            .count();
        self.config.min_pool_size.saturating_sub(occupied)
    }

    /// 选出这次要登录的账号并标记为 `Connecting`，优先选最久没有尝试过的。
    /// 网关满员时，到重试时间才放行，且每次只放行一个。
    fn claim_accounts_locked(
        &self,
        state: &mut PoolState,
        now: Instant,
        deadline: Instant,
    ) -> Vec<AccountConfig> {
        let mut limit = self.deficit_locked(state);
        if let Some(retry_at) = state.capacity_retry_at {
            if now < retry_at {
                return Vec::new();
            }
            limit = limit.min(1);
        }

        let mut accounts = Vec::new();
        for _ in 0..limit {
            let Some(node) = state
                .nodes
                .iter_mut()
                .filter(|node| matches!(node.state, AccountState::Idle))
                .min_by_key(|node| node.last_attempt)
            else {
                break;
            };
            node.state = AccountState::Connecting;
            node.backoff_until = Some(deadline);
            node.last_attempt = Some(now);
            accounts.push(node.account.clone());
        }
        if state.capacity_retry_at.is_some() && !accounts.is_empty() {
            // 试探结束后会重新设置；这里兜底，防止试探期间放行其他账号。
            state.capacity_retry_at = Some(deadline + CAPACITY_RETRY_INTERVAL);
        }
        accounts
    }

    /// 网关满员且有账号可以试探时，返回下一次试探的时间。
    async fn capacity_retry_due(&self) -> Option<Instant> {
        let state = self.inner.lock().await;
        let can_retry = self.deficit_locked(&state) > 0
            && state
                .nodes
                .iter()
                .any(|node| matches!(node.state, AccountState::Idle));
        state.capacity_retry_at.filter(|_| can_retry)
    }

    async fn connect_account(
        &self,
        account: &AccountConfig,
        deadline: Instant,
    ) -> Result<Session, PoolError> {
        #[cfg(test)]
        if let Some(connect) = &self.config.test_connect {
            return connect(&account.name);
        }
        let connect = EasyConnectConfig::new(
            &self.config.server,
            account.username.clone(),
            account.password.clone(),
        )
        .with_server_cert_policy(self.config.server_cert_policy.clone())
        .with_captcha_handler(CaptchaHandler::from_async(|_, _| async move {
            Err(CaptchaError::new(
                "captcha callback not configured for smelly-connect-cli",
            ))
        }))
        .connect();
        let session = tokio::time::timeout_at(deadline, connect)
            .await
            .map_err(|_| PoolError::new("session connect timeout"))?
            .map_err(PoolError::session_connect_failed)?;
        Ok(apply_pool_routing(
            session,
            &self.config.local_route_overrides,
            self.config.route_policy,
            self.config.allow_all_routes,
        ))
    }

    async fn recover_account_session(&self, account: &AccountConfig, deadline: Instant) {
        let name = &account.name;
        let result = self.connect_account(account, deadline).await;
        self.finish_connect(name, deadline, result).await;
    }

    async fn finish_connect(
        &self,
        name: &str,
        deadline: Instant,
        result: Result<Session, PoolError>,
    ) {
        let mut state = self.inner.lock().await;
        let was_full = state.capacity_retry_at.is_some();
        let Some(node) = state.nodes.iter_mut().find(|node| {
            node.account.name == name
                && matches!(node.state, AccountState::Connecting)
                && node.backoff_until == Some(deadline)
        }) else {
            // 维护任务已处理超时，不能让迟到的结果覆盖新状态。
            return;
        };
        let mut retry_at = was_full.then(|| Instant::now() + CAPACITY_RETRY_INTERVAL);
        match result {
            Ok(session) => {
                // 登录成功说明已有空位，立即补足其余会话。
                retry_at = None;
                let pooled = self.wrap_live_session(name.to_owned(), session);
                node.state = AccountState::Active(Box::new(pooled));
                node.backoff = self.config.backoff_base;
                node.backoff_until = None;
                state.total_reconnections += 1;
                tracing::info!(account = %name, "recover -> active");
            }
            Err(err) if is_permanent_auth_failure(&err) => {
                node.state = AccountState::Disabled;
                node.backoff_until = None;
                tracing::error!(account = %name, error = %err, "permanent auth failure, -> disabled");
            }
            Err(err) if is_gateway_at_capacity(&err) => {
                // 满员不是账号的问题，不累加退避，由全池统一控制重试节奏。
                node.state = AccountState::Idle;
                node.backoff_until = None;
                retry_at = Some(Instant::now() + CAPACITY_RETRY_INTERVAL);
                tracing::warn!(
                    account = %name,
                    error = %err,
                    retry_secs = CAPACITY_RETRY_INTERVAL.as_secs(),
                    "gateway at capacity, -> idle"
                );
            }
            Err(err) => {
                node.backoff = state::next_backoff(node.backoff, self.config.backoff_max);
                node.backoff_until = Some(Instant::now() + node.backoff);
                node.state = AccountState::Dead;
                tracing::warn!(
                    account = %name,
                    error = %err,
                    backoff_secs = node.backoff.as_secs(),
                    "recover failed, -> dead"
                );
            }
        }
        state.capacity_retry_at = retry_at;
        if was_full || retry_at.is_some() {
            self.maintenance_wake.notify_one();
        }
        state.notify.notify_waiters();
    }
}

fn is_permanent_auth_failure(error: &PoolError) -> bool {
    error
        .underlying_error()
        .is_some_and(smelly_connect::Error::is_permanent_auth_failure)
}

fn apply_pool_routing(
    session: Session,
    local_route_overrides: &LocalRouteOverrides,
    route_policy: RoutePolicy,
    allow_all_routes: bool,
) -> Session {
    let merged_local_route_overrides =
        merge_local_route_overrides(session.local_route_overrides(), local_route_overrides);
    session
        .with_local_route_overrides(merged_local_route_overrides)
        .with_route_policy(route_policy)
        .with_allow_all_routes(allow_all_routes)
}

fn is_gateway_at_capacity(error: &PoolError) -> bool {
    error
        .underlying_error()
        .is_some_and(smelly_connect::Error::is_gateway_at_capacity)
}

fn merge_local_route_overrides(
    session_local_route_overrides: &LocalRouteOverrides,
    pool_local_route_overrides: &LocalRouteOverrides,
) -> LocalRouteOverrides {
    let mut domain_rules = session_local_route_overrides.domain_rules().clone();
    domain_rules.extend(pool_local_route_overrides.domain_rules().clone());

    let mut ip_rules = session_local_route_overrides.ip_rules().to_vec();
    ip_rules.extend_from_slice(pool_local_route_overrides.ip_rules());

    LocalRouteOverrides::new(domain_rules, ip_rules)
}

fn route_policy_from_default_action(default_action: RoutingDefaultAction) -> RoutePolicy {
    match default_action {
        RoutingDefaultAction::Direct => RoutePolicy::direct_non_resource_targets(),
        RoutingDefaultAction::Block => RoutePolicy::block_non_resource_targets(),
    }
}

fn build_local_route_overrides(
    config: &crate::config::RoutingConfig,
) -> Result<LocalRouteOverrides, PoolError> {
    let mut domain_rules = HashMap::new();
    for rule in &config.domain_rules {
        let domain = normalize_override_domain(&rule.domain);
        if domain.is_empty() {
            return Err(PoolError::new("routing.domain_rules contains empty domain"));
        }
        domain_rules.insert(
            domain,
            smelly_connect::resource::DomainRule {
                port_min: rule.port_min,
                port_max: rule.port_max,
                protocol: rule.protocol,
            },
        );
    }

    let mut ip_rules = Vec::with_capacity(config.ip_rules.len());
    for rule in &config.ip_rules {
        let ip_min = rule
            .ip_min
            .parse::<IpAddr>()
            .map_err(|_| PoolError::new(format!("invalid routing ip_min: {}", rule.ip_min)))?;
        let ip_max = rule
            .ip_max
            .as_deref()
            .unwrap_or(&rule.ip_min)
            .parse::<IpAddr>()
            .map_err(|_| {
                PoolError::new(format!(
                    "invalid routing ip_max: {}",
                    rule.ip_max.as_deref().unwrap_or(&rule.ip_min)
                ))
            })?;
        ip_rules.push(smelly_connect::resource::IpRule {
            ip_min,
            ip_max,
            port_min: rule.port_min,
            port_max: rule.port_max,
            protocol: rule.protocol,
        });
    }

    Ok(LocalRouteOverrides::new(domain_rules, ip_rules))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::Mutex as StdMutex;

    use smelly_connect::error::{AuthError, ControlPlaneError, LoginRejectionReason};
    use smelly_connect::resolver::SessionResolver;
    use smelly_connect::resource::ResourceSet;
    use smelly_connect::transport::TransportStack;

    use super::*;

    fn test_pool(
        accounts: usize,
        min_pool_size: usize,
        connect: impl Fn(&str) -> Result<Session, PoolError> + Send + Sync + 'static,
    ) -> SessionPool {
        SessionPool {
            inner: Arc::new(Mutex::new(PoolState {
                nodes: (0..accounts)
                    .map(|index| AccountNode {
                        account: AccountConfig {
                            name: format!("acct-{index}"),
                            username: String::new(),
                            password: String::new(),
                        },
                        state: AccountState::Idle,
                        backoff: Duration::from_secs(30),
                        backoff_until: None,
                        last_attempt: None,
                    })
                    .collect(),
                cursor: 0,
                total_reconnections: 0,
                capacity_retry_at: None,
                notify: Arc::default(),
            })),
            maintenance: PoolMaintenance::new_shared(),
            maintenance_wake: Arc::default(),
            user_refs: Arc::new(AtomicUsize::new(1)),
            counts_for_shutdown: true,
            config: PoolConfig {
                healthcheck_interval: Duration::from_secs(60),
                connect_timeout: Duration::from_secs(5),
                local_route_overrides: LocalRouteOverrides::default(),
                route_policy: RoutePolicy::default(),
                allow_all_routes: true,
                keepalive_target: None,
                server: String::new(),
                server_cert_policy: smelly_connect::ServerCertPolicy::Verify,
                min_pool_size,
                backoff_base: Duration::from_secs(30),
                backoff_max: Duration::from_secs(600),
                test_connect: Some(Arc::new(connect)),
            },
        }
    }

    fn test_session() -> Session {
        Session::new(
            Ipv4Addr::LOCALHOST,
            ResourceSet::default(),
            SessionResolver::new(HashMap::new(), None, HashMap::new()),
            TransportStack::new(|_| async { Err(std::io::Error::other("unused")) }),
        )
    }

    fn at_capacity() -> PoolError {
        PoolError::session_connect_failed(smelly_connect::Error::ControlPlane(
            ControlPlaneError::from_auth_error(AuthError::LoginRejected {
                result: 0,
                reason: LoginRejectionReason::GatewayAtCapacity,
                message: None,
            }),
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn full_gateway_is_probed_by_one_account_and_refilled_once_available() {
        let started = Instant::now();
        let attempts = Arc::new(StdMutex::new(Vec::new()));
        let pool = test_pool(8, 3, {
            let attempts = Arc::clone(&attempts);
            move |name| {
                let elapsed = started.elapsed();
                attempts.lock().unwrap().push((elapsed, name.to_owned()));
                if elapsed < Duration::from_secs(300) {
                    Err(at_capacity())
                } else {
                    Ok(test_session())
                }
            }
        });

        pool.maintenance_tick().await;
        pool.spawn_background_maintenance_task();
        tokio::time::sleep(Duration::from_secs(299)).await;
        assert_eq!(pool.ready_count().await, 0);
        {
            let attempts = attempts.lock().unwrap();
            let probes = &attempts[3..];
            assert_eq!(probes.len(), 29);
            assert!(
                probes
                    .windows(2)
                    .all(|pair| pair[1].0 - pair[0].0 >= CAPACITY_RETRY_INTERVAL)
            );
            // 各账号轮流试探，不会一直用同一个。
            let mut first_round: Vec<_> = attempts[..8].iter().map(|(_, name)| name).collect();
            first_round.sort();
            first_round.dedup();
            assert_eq!(first_round.len(), 8);
        }

        // 空出名额后，不超过一个试探间隔就补足目标会话数。
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert_eq!(pool.ready_count().await, 3);
        assert_eq!(attempts.lock().unwrap().len(), 3 + 29 + 3);
        let state = pool.inner.lock().await;
        assert!(state.capacity_retry_at.is_none());
        assert!(
            state
                .nodes
                .iter()
                .all(|node| node.backoff == Duration::from_secs(30))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_probe_backs_off_that_account_and_keeps_probing() {
        let started = Instant::now();
        let pool = test_pool(3, 1, move |_| match started.elapsed().as_secs() {
            0..5 => Err(at_capacity()),
            5..15 => Err(PoolError::new("session connect timeout")),
            _ => Ok(test_session()),
        });

        pool.maintenance_tick().await;
        pool.spawn_background_maintenance_task();
        tokio::time::sleep(Duration::from_secs(15)).await;
        let dead = pool.summary().await.dead_nodes;
        assert_eq!((pool.ready_count().await, dead), (0, 1));

        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pool.ready_count().await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_failures_wait_for_regular_maintenance() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(4, 1, {
            let attempts = Arc::clone(&attempts);
            move |_| {
                attempts.fetch_add(1, Ordering::Relaxed);
                Err(PoolError::new("session connect timeout"))
            }
        });

        pool.maintenance_tick().await;
        pool.spawn_background_maintenance_task();
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(pool.capacity_retry_due().await, None);
        assert_eq!(pool.summary().await.dead_nodes, 1);
    }

    #[test]
    fn pool_error_preserves_typed_smelly_connect_error() {
        let source = smelly_connect::Error::Transport(
            smelly_connect::error::TransportError::ConnectTimedOut,
        );
        let err = PoolError::session_connect_failed(source.clone());

        assert!(matches!(err, PoolError::SessionConnectFailed(_)));
        assert_eq!(err.underlying_error(), Some(&source));
    }
}
