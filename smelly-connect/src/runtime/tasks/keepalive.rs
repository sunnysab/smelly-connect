use std::io;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{Error, TransportError};
use crate::transport::{TransportStack, VpnStream};

/// 从建联到收到响应的总时限；读完剩余响应另有一个同样长的时限。
const HTTP_GET_TIMEOUT: Duration = Duration::from_secs(10);
/// 保活不关心响应内容，超过这个长度就直接断开。
const HTTP_MAX_DRAIN_BYTES: u64 = 64 * 1024;

/// HTTP GET 保活的目标，格式为 `[http://]host[:port][/path]`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpKeepAliveTarget {
    pub(crate) host: String,
    pub(crate) port: u16,
    path: String,
}

impl FromStr for HttpKeepAliveTarget {
    type Err = io::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |reason: &str| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid http keepalive target {value:?}: {reason}"),
            )
        };
        let value = value.trim();
        let url = if value.contains("://") {
            reqwest::Url::parse(value)
        } else {
            reqwest::Url::parse(&format!("http://{value}"))
        }
        .map_err(|err| invalid(&err.to_string()))?;
        if url.scheme() != "http" {
            return Err(invalid("only http is supported"));
        }
        let host = url.host_str().ok_or_else(|| invalid("missing host"))?;
        if host.starts_with('[') {
            return Err(invalid("ipv6 is not supported"));
        }
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        Ok(Self {
            host: host.to_string(),
            port: url.port().unwrap_or(80),
            path,
        })
    }
}

impl HttpKeepAliveTarget {
    fn request(&self) -> String {
        let port = match self.port {
            80 => String::new(),
            port => format!(":{port}"),
        };
        format!(
            "GET {} HTTP/1.1\r\nHost: {}{port}\r\nUser-Agent: smelly-connect\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            self.path, self.host
        )
    }

    /// 经隧道发送一次 GET，收到任意状态码的 HTTP 响应即成功。
    ///
    /// 隧道已关闭时保留原错误类型；其余失败只说明目标没有正常应答，统一为 `TimedOut`。
    pub(crate) async fn get(&self, transport: &TransportStack, addr: SocketAddr) -> io::Result<()> {
        let mut stream = tokio::time::timeout(HTTP_GET_TIMEOUT, async {
            let mut stream = transport
                .connect(addr)
                .await
                .map_err(|err| match err.kind() {
                    io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof => err,
                    _ => no_response(err),
                })?;
            self.exchange(&mut stream).await.map_err(no_response)?;
            Ok::<_, io::Error>(stream)
        })
        .await
        .map_err(no_response)??;

        // 尽量读完响应，让连接正常关闭；这一步的结果不影响保活判定。
        let _ = tokio::time::timeout(HTTP_GET_TIMEOUT, async {
            let mut body = (&mut stream).take(HTTP_MAX_DRAIN_BYTES);
            tokio::io::copy(&mut body, &mut tokio::io::sink()).await?;
            stream.shutdown().await
        })
        .await;
        Ok(())
    }

    async fn exchange(&self, stream: &mut VpnStream) -> io::Result<()> {
        stream.write_all(self.request().as_bytes()).await?;
        stream.flush().await?;
        let mut prefix = [0_u8; 5];
        stream.read_exact(&mut prefix).await?;
        if &prefix != b"HTTP/" {
            return Err(io::Error::other("unexpected response"));
        }
        Ok(())
    }
}

fn no_response(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("http keepalive got no response: {err}"),
    )
}

pub struct KeepaliveHandle {
    pub(crate) shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) task: Option<tokio::task::JoinHandle<()>>,
}

impl KeepaliveHandle {
    pub async fn shutdown(mut self) -> Result<(), Error> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.await
                .map_err(|err| Error::Transport(TransportError::ConnectFailed(err.to_string())))?;
        }
        Ok(())
    }
}

impl Drop for KeepaliveHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
