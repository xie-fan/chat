use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

pub type LocalToolHandler =
    Arc<dyn Fn(String, String, Value) -> BoxFuture<'static, (u16, Value)> + Send + Sync>;

const MAX_BODY: usize = 4 * 1024 * 1024;

pub struct LoopbackProxy {
    pub base_url: String,
    pub nonce: String,
    shutdown: Option<oneshot::Sender<()>>,
}

impl LoopbackProxy {
    pub async fn start(
        server_base_url: impl Into<String>,
        upstream_bearer: impl Into<String>,
        worker_only: bool,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("绑定 loopback proxy 失败：{e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let nonce = random_nonce();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let server_base_url = server_base_url.into().trim_end_matches('/').to_string();
        let bearer = upstream_bearer.into();
        let nonce_for_task = nonce.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let base = server_base_url.clone();
                        let token = bearer.clone();
                        let expected = nonce_for_task.clone();
                        tokio::spawn(async move { let _ = serve(stream, base, token, expected, worker_only).await; });
                    }
                }
            }
        });
        Ok(Self {
            base_url: format!("http://{}", addr),
            nonce,
            shutdown: Some(shutdown_tx),
        })
    }

    pub async fn start_local(handler: LocalToolHandler, worker_only: bool) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("绑定 loopback proxy 失败：{e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let nonce = random_nonce();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let expected = nonce.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => { let Ok((stream,_)) = accepted else { break }; let h=handler.clone(); let n=expected.clone(); tokio::spawn(async move { let _=serve_local(stream,h,n,worker_only).await; }); }
                }
            }
        });
        Ok(Self {
            base_url: format!("http://{}", addr),
            nonce,
            shutdown: Some(shutdown_tx),
        })
    }

    pub fn url(&self) -> &str {
        &self.base_url
    }
    pub fn nonce(&self) -> &str {
        &self.nonce
    }
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for LoopbackProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn serve(
    stream: TcpStream,
    base: String,
    bearer: String,
    nonce: String,
    worker_only: bool,
) -> Result<(), String> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 || head.len() > 64 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&line);
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let request = lines.next().unwrap_or_default();
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let mut content_length = 0usize;
    let mut bridge_nonce = None;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(usize::MAX);
            }
            if key.eq_ignore_ascii_case("x-bridge-nonce") {
                bridge_nonce = Some(value.trim().to_string());
            }
        }
    }
    let mut body = Vec::new();
    let header_end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| head.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
        .unwrap_or(head.len());
    body.extend_from_slice(&head[header_end..]);
    if content_length > MAX_BODY {
        return response(&mut reader, 413, "body too large", vec![]).await;
    }
    if content_length > body.len() {
        let mut rest = vec![0u8; content_length - body.len()];
        reader
            .read_exact(&mut rest)
            .await
            .map_err(|e| e.to_string())?;
        body.extend_from_slice(&rest);
    }
    let allowed = if worker_only {
        path == "/v1/supervisor-tools/report-progress"
    } else {
        path.starts_with("/v1/supervisor-tools/")
    };
    if !constant_time_eq(
        bridge_nonce.as_deref().unwrap_or_default().as_bytes(),
        nonce.as_bytes(),
    ) || !allowed
    {
        return response(&mut reader, 403, "forbidden", vec![]).await;
    }
    if method != "GET" && method != "POST" {
        return response(&mut reader, 405, "method not allowed", vec![]).await;
    }
    let upstream = format!("{}{}", base, path);
    let client = crate::http_client();
    let builder = match method {
        "GET" => client.get(upstream),
        _ => client
            .post(upstream)
            .header("Content-Type", "application/json")
            .body(body),
    }
    .bearer_auth(bearer);
    let upstream_response = builder.send().await.map_err(|e| e.to_string())?;
    let status = upstream_response.status().as_u16();
    let bytes = upstream_response
        .bytes()
        .await
        .map_err(|e| e.to_string())?
        .to_vec();
    response(&mut reader, status, "", bytes).await
}

async fn response<R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    reader: &mut BufReader<R>,
    status: u16,
    reason: &str,
    body: Vec<u8>,
) -> Result<(), String> {
    let stream = reader.get_mut();
    let phrase = if reason.is_empty() {
        status_phrase(status)
    } else {
        reason
    };
    let header = format!("HTTP/1.1 {} {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n", status, phrase, body.len());
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn serve_local(
    stream: TcpStream,
    handler: LocalToolHandler,
    nonce: String,
    worker_only: bool,
) -> Result<(), String> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&line);
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
        if head.len() > 64 * 1024 {
            return Ok(());
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let req = lines.next().unwrap_or("");
    let mut parts = req.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let mut len = 0usize;
    let mut got = "";
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(usize::MAX);
            }
            if k.eq_ignore_ascii_case("x-bridge-nonce") {
                got = v.trim();
            }
        }
    }
    let end = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| head.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
        .unwrap_or(head.len());
    let mut body = head[end..].to_vec();
    if len > MAX_BODY {
        return response(&mut reader, 413, "", vec![]).await;
    }
    if len > body.len() {
        let mut r = vec![0; len - body.len()];
        reader.read_exact(&mut r).await.map_err(|e| e.to_string())?;
        body.extend(r);
    }
    let allowed = if worker_only {
        path == "/v1/supervisor-tools/report-progress"
    } else {
        path.starts_with("/v1/supervisor-tools/")
    };
    if !constant_time_eq(got.as_bytes(), nonce.as_bytes()) || !allowed {
        return response(&mut reader, 403, "", vec![]).await;
    }
    if method != "POST" {
        return response(&mut reader, 405, "", vec![]).await;
    }
    let json = if body.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return response(&mut reader, 400, "", vec![]).await,
        }
    };
    let (status, val) = handler(method.to_string(), path.to_string(), json).await;
    let bytes = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
    response(&mut reader, status, "", bytes).await
}

fn status_phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Upstream",
    }
}
fn random_nonce() -> String {
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = (rand::random::<u64>() >> ((i % 8) * 8)) as u8;
    }
    hex::encode(bytes)
}
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn nonce_and_path_are_enforced() {
        let mut proxy = LoopbackProxy::start("http://127.0.0.1:1", "secret", false)
            .await
            .unwrap();
        let mut stream = TcpStream::connect(proxy.base_url.trim_start_matches("http://"))
            .await
            .unwrap();
        let request = format!(
            "GET /v1/conversations HTTP/1.1\r\nHost: localhost\r\nX-Bridge-Nonce: {}\r\n\r\n",
            proxy.nonce
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = vec![0; 128];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("403"));
        proxy.shutdown();
    }
}
