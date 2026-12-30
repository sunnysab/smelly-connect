# smelly-connect

Rust 实现的 EasyConnect VPN 客户端。

## 架构

```
┌─────────────────────────────────┐
│        smelly-connect-cli        │  ← 多账号池 / HTTP & SOCKS5 代理 / 管理 API
│    (config.toml / CLI 命令)      │
├─────────────────────────────────┤
│        smelly-connect            │  ← 控制面登录 / 资源解析 / 数据面 / TCP/UDP/ICMP
│  (Session / TransportStack /     │
│   netstack smoltcp)              │
├─────────────────────────────────┤
│          smelly-tls              │  ← TLS 1.1 隧道 (RC4-SHA / null compression)
│   (EasyConnect 旧式隧道)         │
└─────────────────────────────────┘
```

- **smelly-connect** — 控制面认证、资源解析、会话管理、基于 smoltcp 的用户态 TCP/IP 栈、HTTP/SOCKS5 代理库。
- **smelly-connect-cli** — CLI 工具，支持前台 `proxy` 服务、`test` 诊断、`inspect` / `status` / `routes` 查询，可选管理 API。
- **smelly-tls** — 面向 EasyConnect 旧协议的 TLS 1.1 客户端，用于数据面隧道握手与加解密。完整数据隧道仅支持 RC4-SHA 和 null compression；token 引导阶段还可协商 AES-128-SHA。

主库版本：`smelly-connect v0.7.2`

## 快速开始

```bash
# 构建
cargo build --workspace

# 运行所有测试
cargo test --workspace

# 构建 CLI（release）
cargo build -p smelly-connect-cli --release

# 带管理 API 的构建
cargo build -p smelly-connect-cli --release --features management-api
```

### 最小配置

创建 `config.toml`：

```toml
[vpn]
server = "vpn1.sit.edu.cn"

[pool]
min_pool_size = 1

[[accounts]]
name = "my-account"
username = "your_username"
password = "your_password"

[proxy.http]
enabled = true
listen = "127.0.0.1:8080"

[proxy.socks5]
enabled = false
listen = "127.0.0.1:1080"
```

启动代理：

```bash
smelly-connect-cli proxy
```

测试：

```bash
curl -x http://127.0.0.1:8080 https://jwxt.sit.edu.cn -I
```

## 配置参考

### `[vpn]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `server` | string | **必填** | VPN 服务器地址（不带协议前缀） |
| `enable_keepalive` | bool | `true` | 保活总开关（兼容旧名 `enable_icmp_keepalive`） |
| `default_keepalive_host` | string | — | 保活目标，格式为 `[http://]host[:port][/path]`，不支持 HTTPS；未设置则不启动保活 |
| `keepalive_interval_secs` | u64 | `10` | 两次保活请求之间的等待秒数，必须大于 0 |
| `ca_cert` | string | — | 自定义 CA 证书路径（PEM 或 DER 格式） |
| `insecure_skip_verify` | bool | `false` | 跳过服务端证书验证 |

旧式 TLS 握手漏发中间证书时，客户端可从同一网关、同一 IP 和端口的已验证现代 TLS 握手补齐中间证书，并使用原有 CA 信任范围重新验证旧式证书链和主机名。客户端不会采信未验证的证书，也不会请求证书中提供的外部地址。仍建议管理员配置旧式 TLS 返回完整证书链。

### `[pool]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `min_pool_size` | u64 | `1` | 连接池持续维护的目标会话数 |
| `connect_timeout_secs` | u64 | `20` | 回退超时（被会话和上游 TCP 建联的细粒度超时覆盖） |
| `session_connect_timeout_secs` | u64 | `connect_timeout_secs` | 单会话建联超时 |
| `healthcheck_interval_secs` | u64 | `60` | 健康检查间隔 |
| `backoff_base_secs` | u64 | `30` | 指数退避基数，首次等待为基数的两倍，不超过最大等待时间 |
| `backoff_max_secs` | u64 | `600` | 摘除后最大恢复等待 |

### `[[accounts]]` （数组）

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | string | 账号标签（用于日志和 metrics） |
| `username` | string | EasyConnect 用户名 |
| `password` | string | EasyConnect 密码 |

### `[proxy]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `upstream_tcp_connect_timeout_secs` | u64 | `connect_timeout_secs` | 代理到上游的 TCP 建联超时 |
| `shutdown_drain_timeout_secs` | u64 | `30` | 收到 SIGINT 后优雅关闭等待时间 |

### `[proxy.http]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `enabled` | bool | — | 是否启用 HTTP 代理 |
| `listen` | string | — | 监听地址，如 `"127.0.0.1:8080"` |

### `[proxy.socks5]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `enabled` | bool | — | 是否启用 SOCKS5 代理 |
| `listen` | string | — | 监听地址，如 `"127.0.0.1:1080"` |
| `udp_associate_idle_timeout_secs` | u64 | — | UDP ASSOCIATE 空闲超时；`0` 或未设置表示不超时 |

### `[routing]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `allow_all` | bool | `false` | 强制所有流量走 VPN（优先级最高） |
| `default_action` | string | `"direct"` | 未命中规则的默认动作：`"direct"` 直连 / `"block"` 拒绝 |

`[[routing.domain_rules]]` 和 `[[routing.ip_rules]]` 为本地追加规则，与 VPN 服务端下发规则取并集：

```toml
[[routing.domain_rules]]
domain = "*.foo.edu.cn"
port_min = 443
port_max = 443
protocol = "tcp"

[[routing.ip_rules]]
ip_min = "42.62.107.1"
ip_max = "42.62.107.254"
protocol = "all"
```

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `domain` / `ip_min` | string | — | 域名（支持 `*` 前缀通配）或起始 IP |
| `ip_max` | string | 同 `ip_min` | 结束 IP（仅 `ip_rules`；可省略表示单 IP） |
| `port_min` | u16 | `1` | 起始端口 |
| `port_max` | u16 | `65535` | 结束端口 |
| `protocol` | string | `"all"` | `"tcp"` / `"udp"` / `"all"` |

### `[management]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `enabled` | bool | `false` | 启用管理 API（需编译 `management-api` feature） |
| `listen` | string | `"127.0.0.1:9090"` | TCP 监听地址，或 Unix 域套接字地址 `"unix:/absolute/path"` |

### `[logging]`

| 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `mode` | string | `"stdout"` | 日志输出：`"stdout"` / `"file"` / `"stdout+file"` / `"off"` |
| `level` | string | `"info"` | 日志级别：`"error"` / `"warn"` / `"info"` / `"debug"` |
| `file` | string | `"smelly-connect.log"` | 日志文件路径 |

日志文件采用追加模式写入，不做轮转。

## CLI 命令

配置优先级：CLI 显式参数 > `config.toml` > 内建默认值。

### `proxy` — 启动代理服务

```bash
smelly-connect-cli proxy
smelly-connect-cli proxy --listen-http 0.0.0.0:8080 --listen-socks5 0.0.0.0:1080
smelly-connect-cli proxy --allow-all            # 所有目标强制走 VPN
smelly-connect-cli proxy --min-pool-size 4      # 覆盖 pool.min_pool_size
smelly-connect-cli proxy --keepalive-host jwxt.sit.edu.cn
```

启动后，HTTP 代理和 SOCKS5 代理（按配置）同时监听。收到 SIGINT/SIGTERM 后进入优雅关闭，等待 `shutdown_drain_timeout_secs` 排空现有连接后退出。

### `test` — 连接诊断

```bash
smelly-connect-cli test tcp jwxt.sit.edu.cn:443    # TCP 建联测试
smelly-connect-cli test icmp 8.8.8.8               # ICMP ping
smelly-connect-cli test http https://jwxt.sit.edu.cn/  # HTTP GET（经 VPN）
smelly-connect-cli test legacy-probe               # EasyConnect 旧协议全面探测
```

`legacy-probe` 会执行一系列诊断步骤：请求 IP、打开收发隧道、同连接重握手、同 IP 第二对隧道（同/不同租约）、完整建联后的 authserver/jwxt/xg 连通性、断后恢复、token 刷新等。

### `inspect` — 路由 / 会话检查

```bash
smelly-connect-cli inspect route jwxt.sit.edu.cn 443   # 检查目标路由结果
smelly-connect-cli inspect session                      # 查看已配置 / 就绪账号数
```

### `routes` / `status` — 管理 API 查询

```bash
smelly-connect-cli routes                                # 使用配置的管理地址拉取路由规则
smelly-connect-cli status                                # 使用配置的管理地址拉取健康状态和统计
smelly-connect-cli status --management-api 127.0.0.1:9090 # 覆盖管理地址
smelly-connect-cli status --management-api unix:/run/smelly-connect/management.sock
```

均通过管理 API 获取数据，客户端配置和目标服务都需要启用 management API。`routes` 使用配置的 `[management].listen`；`status` 默认使用该地址，也可用 `--management-api` 覆盖为 TCP 或 Unix 地址。

## 管理 API

编译时需启用 `management-api` feature，运行时需配置 `[management].enabled = true`。默认监听 TCP 回环地址 `127.0.0.1:9090`。管理 API 没有应用层鉴权，应限制 TCP 监听地址和网络访问范围。

在支持 Unix 域套接字的平台上，也可使用绝对路径监听：

```toml
[management]
enabled = true
listen = "unix:/run/smelly-connect/management.sock"
```

启动前须确保套接字的直接父目录 `/run/smelly-connect` 已存在、由可信用户控制，且组用户和其他用户均无访问权限，常用权限为 `0700`；运行服务的用户需要有相应目录权限。套接字文件权限为 `0600`，允许连接套接字的用户可以访问管理 API。

服务优雅退出时会清理套接字；异常结束后文件可能残留。确认没有进程绑定该套接字后，再手工清理残留文件。对已存在的路径应先确认其用途，不要一律删除。

```bash
# status 和 routes 默认使用配置中的 Unix 地址
smelly-connect-cli status
smelly-connect-cli routes

# HTTP URL 的主机名是占位符，实际连接通过 Unix 套接字
curl --unix-socket /run/smelly-connect/management.sock http://localhost/healthz
curl --unix-socket /run/smelly-connect/management.sock http://localhost/routes
```

| 端点 | 说明 |
|---|---|
| `GET /healthz` | 池健康摘要（节点状态计数） |
| `GET /stats` | 连接统计、流量统计、503 计数（按 http/socks5 分开） |
| `GET /nodes` | 逐节点状态、失败次数、当前阶段 |
| `GET /routes` | 当前已加载的域名规则、IP 规则、静态 DNS |
| `GET /metrics` | Prometheus 文本格式的运行指标 |

### 指标

`/metrics` 的 `Content-Type` 为 `text/plain; version=0.0.4; charset=utf-8`，可直接作为 Prometheus 的抓取目标。所有指标以 `smelly_` 开头，按协议区分的指标带 `protocol="http"|"socks5"` 标签，数值与 `/stats` 一致。

| 指标 | 类型 | 说明 |
|---|---|---|
| `smelly_open_fds{type="socket\|pipe\|anon\|other"}` | gauge | 当前进程打开的 fd 数，每次抓取时扫描 `/proc/self/fd` 按 link 目标分类；仅 Linux 可用，`/proc` 未挂载时该组指标不输出 |
| `smelly_connections_in_flight{protocol}` | gauge | 已接受、尚未结束的代理连接数（占用监听器并发名额） |
| `smelly_http_tunnels_active` | gauge | 已建立、仍在转发的 CONNECT 隧道数 |
| `smelly_listener_accept_errors_total{protocol,errno}` | counter | 监听器 `accept` 失败次数，按 errno 分组，常见值 `24` 为 EMFILE、`23` 为 ENFILE |
| `smelly_over_capacity_rejects_total{protocol}` | counter | 因达到并发上限而返回 503 的连接数 |
| `smelly_service_unavailable_no_ready_session_total{protocol}` | counter | 因没有可用会话而返回 503 的请求数 |
| `smelly_pool_accounts{state}` | gauge | 账号状态计数，`state` 取 `idle`、`connecting`、`active`、`dead`、`disabled` |
| `smelly_pool_reconnections_total` | counter | 会话重连总次数 |
| `smelly_connections_current{protocol}` | gauge | 已连上上游、仍在转发的连接数 |
| `smelly_connections_total{protocol}` | counter | 已连上上游的连接总数 |
| `smelly_client_to_upstream_bytes_total{protocol}` | counter | 客户端发往上游的字节数 |
| `smelly_upstream_to_client_bytes_total{protocol}` | counter | 上游发回客户端的字节数 |

`smelly_open_fds` 的四类之和即进程当前的 fd 总数，其中包含抓取请求自身占用的连接和扫描时持有的目录 fd。fd 数逼近上限时，对比 `socket`、`pipe`、`anon` 的增长趋势，再结合 `smelly_connections_in_flight` 和 `smelly_http_tunnels_active` 判断是连接堆积还是句柄泄漏。
## 连接池

连接池只将请求分配给 `Active` 会话。启动时和定期维护时，如果可用和正在连接的会话总数不足 `min_pool_size`，连接池会从 `Idle` 账号中补足缺口。

```text
Idle → Connecting → Active
Connecting → Disabled（凭据错误）
Connecting → Dead（暂时失败）
Active → Dead（会话失效）
Dead → Idle（退避到期）
```

登录被拒时，优先读取网关返回的 `Message`；如果字段缺失或内容为空，则读取 `Note`。两者使用相同的脱敏和长度限制。

- **在线用户数已满**：网关返回 `Result=0` 和 `Number of licensed users has reached the upper limit!` 时，账号回到 `Idle`，不累加退避。满员期间，全池每隔约 10 秒只用一个账号试探，各账号轮流；试探成功后立即补足其余会话。
- **凭据错误**：仅当网关返回 `Result=0` 且提示为“密码错误”或 `Invalid username or password!` 时，账号进入 `Disabled`，不再自动重试。修正用户名或密码后重启进程。
- **其他失败**：未知拒绝、无效响应和连接超时均进入 `Dead`，按指数退避等待。退避到期后，维护任务将账号转回 `Idle`。网关提示文案不同也会走这条路径，请留意登录失败日志。
- **保活判定**：每隔 `keepalive_interval_secs` 秒经隧道向 `default_keepalive_host` 发送一次 HTTP GET，收到任意状态码的响应即为成功，不跟随重定向。10 秒内没有响应时，只要隧道期间收到过其他数据包，就认为会话正常；连续 3 次既无回应也没收到数据，才判定会话失效，因此间隔越长，发现失效越慢。建联时发现隧道已关闭则立即判定失效。
- HTTP 空 upstream 返回 `503 Service Unavailable`；SOCKS5 返回 `0x03 Network Unreachable`
- 听众 fd 耗尽（`EMFILE`/`ENFILE`）时，代理自动退避重试 `accept()`，不会崩溃

## 已验证链路

- 连接 `vpn1.sit.edu.cn`，获取 EasyConnect 分配的客户端 IP
- 访问 `https://jwxt.sit.edu.cn/`，完整 TLS 握手
- 连续业务请求 10 分钟保活
- 纯 idle 10 分钟，仅靠 ICMP keepalive，结束后再次访问成功
- 多账号池轮询，单个账号故障自动摘除

## 当前约束

- 仅支持 EasyConnect 协议
- 实现重点在 Linux
- 仅支持 IPv4
- 图形验证码由外部回调提供，不内置识别

## 部署

### Docker

```bash
docker build -t smelly-connect-cli:latest .
docker run --rm \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:1080:1080 \
  -p 127.0.0.1:9090:9090 \
  -v "$(pwd)/config.toml:/etc/smelly-connect/config.toml:ro" \
  smelly-connect-cli:latest
```

容器内的监听地址与宿主机端口映射分别配置。使用上面的 `docker run` 或 Compose 时，需要将挂载配置中要使用的服务监听在容器的 `0.0.0.0`，例如：

```toml
[proxy.http]
enabled = true
listen = "0.0.0.0:8080"

[proxy.socks5]
enabled = true
listen = "0.0.0.0:1080"

[management]
enabled = false
listen = "0.0.0.0:9090"
```

容器内监听 `127.0.0.1` 时，宿主机端口映射无法访问该服务。示例和 Compose 的端口仅绑定宿主机 IPv4 回环地址；容器内的 `0.0.0.0` 监听仍可能被同一 Docker 网络中的其他容器访问。管理 API 默认关闭，只有需要时才启用；它没有认证，应限制 Docker 网络的访问范围。

上面的 `docker run` 示例只发布 TCP 端口。SOCKS5 UDP ASSOCIATE 使用动态 UDP 端口，在常规桥接网络下，此示例不保证 UDP 转发可用。

镜像入口会先以 root 读取挂载的配置文件，再复制到容器内仅 `vpn:vpn` 可读的位置，然后以 `vpn:vpn` 启动主进程。因此宿主机上的 `config.toml` 即使保持 `0600` 也可以直接挂载使用。

也支持 `docker compose`：见 [`docker-compose.yml`](docker-compose.yml)。

### systemd

1. 二进制安装到 `/usr/local/bin/smelly-connect-cli`
2. 配置文件放到 `/etc/smelly-connect/config.toml`
3. 安装 [`smelly-connect-cli.service`](smelly-connect-cli.service) 到 `/etc/systemd/system/`
4. 创建运行用户：

```bash
sudo useradd --system --home /var/lib/smelly-connect --create-home smelly-connect
sudo systemctl daemon-reload && sudo systemctl enable --now smelly-connect-cli
```

保活请求和 `test icmp` 都走 smoltcp 用户态栈 + EasyConnect 隧道，不依赖宿主机 raw socket；默认 systemd service 无需额外 capabilities。

## 稳定性脚本

`scripts/vpn_stability.py` 的 `--max-time`（或 `MAX_TIME`）限制每次请求的总耗时，包括连接和响应读取；`--connect-timeout`（或 `CONNECT_TIMEOUT`）单独限制连接耗时。保活请求也受总耗时限制。

`health.tsv` 的 `status` 表示 HTTP 可达性：请求完成且收到任何 HTTP 状态码均为 `ok`，请求异常或超时为 `fail`；该状态不表示业务健康。

## 代码导航

- `smelly-connect/src/config.rs` — 连接配置与会话启动
- `smelly-connect/src/session.rs` — `Session`：`connect_tcp()`、`bind_udp()`、`icmp_ping()`、`reqwest_client()`
- `smelly-connect/src/kernel/` — EasyConnect 协议内核：控制面解析、隧道报文构造
- `smelly-connect/src/transport/netstack.rs` — 基于 smoltcp 的用户态 TCP/IP 栈（actor 模型）
- `smelly-connect/src/runtime/` — 控制面流程、数据面运行时、后台任务
- `smelly-connect-cli/src/pool/` — 多账号连接池、健康检查、故障转移（state / snapshot / maintenance 子模块）

## 环境变量（示例程序专用）

`smelly-connect` 下的 examples 使用显式环境变量，不依赖 `.env` 或 `dotenv`：

- `VPN_HOST` / `VPN_URL` — VPN 服务器地址
- `VPN_USER` / `VPN_PASS` — 登录凭据
- `TARGET_URL` / `TARGET_HOST` / `TARGET_PORT` — 测试目标
- `HOLD_SECONDS` — 保活时长
- `SMOKE_TCP=1` / `SMOKE_ICMP=1` — 单项冒烟测试
- `IDLE_MODE=1` / `KEEPALIVE_ICMP_TARGET` — idle 保活测试

```bash
# 获取分配 IP
export VPN_URL=https://vpn1.sit.edu.cn
export VPN_USER=your_username VPN_PASS=your_password
cargo run -p smelly-connect --example request_ip

# 访问 jwxt
TARGET_URL=https://jwxt.sit.edu.cn/
cargo run -p smelly-connect --example fetch_jwxt

# idle 保活 10 分钟
KEEPALIVE_ICMP_TARGET=jwxt.sit.edu.cn IDLE_MODE=1 HOLD_SECONDS=600
cargo run -p smelly-connect --example fetch_jwxt
```

## 库用法

```rust
use smelly_connect::{CaptchaHandler, EasyConnectConfig, TargetAddr};

let config = EasyConnectConfig::new("vpn1.sit.edu.cn", "user", "pass")
    .with_captcha_handler(CaptchaHandler::from_async(|_image, _mime| async {
        Ok("code".into())
    }));

let session = config.connect().await?;

// TCP 连接
let stream = session.connect_tcp(("jwxt.sit.edu.cn", 443)).await?;

// reqwest 客户端（自动走 VPN）
let reqwest_client = session.reqwest_client()?;

// ICMP keepalive
let handle = session.start_icmp_keepalive("jwxt.sit.edu.cn", Duration::from_secs(30)).await?;

// SOCKS5 / 本地 HTTP 代理 见 CLI proxy 模式
```
