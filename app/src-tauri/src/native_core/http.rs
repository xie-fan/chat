use super::{Core, Credentials, Session};
use reqwest::{Method, Response, StatusCode};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;
use tauri::State;

impl Session {
    async fn fetch(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        access: &str,
        timeout: Duration,
    ) -> Result<Response, String> {
        if self.stopped() {
            return Err("会话已关闭".into());
        }
        // 只允许当前服务器的相对 API 路径。禁止重定向，以免请求携带登录信息跳到另一个站点。
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.contains('\\')
            || path.contains('#')
        {
            return Err("请求地址无效".into());
        }
        let mut request = self
            .client
            .request(method, format!("{}/v1{}", self.account.server, path))
            .bearer_auth(access);
        if !timeout.is_zero() {
            request = request.timeout(timeout);
        }
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body);
        }
        request.send().await.map_err(|e| {
            if e.is_timeout() {
                "连接超时，请稍后再试".into()
            } else {
                e.without_url().to_string()
            }
        })
    }

    // WS 重连和前台的 HTTP 401 共用同一把锁。等待者看到 access 已变化后直接复用结果。
    async fn refresh(&self, previous: &str) -> Result<Credentials, String> {
        let mut auth = self.auth.lock().await;
        if self.stopped() {
            return Err("会话已关闭".into());
        }
        if auth.access != previous {
            return Ok(auth.clone());
        }
        let response = self
            .client
            .post(format!("{}/v1/auth/refresh", self.account.server))
            .json(&json!({"refresh_token":auth.refresh}))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status();
        let data = response.json::<Value>().await.map_err(|_| "刷新响应无效")?;
        if self.stopped() {
            return Err("会话已关闭".into());
        }
        if !status.is_success() {
            match (status, data["error"].as_str()) {
                (
                    StatusCode::UNAUTHORIZED,
                    Some("invalid refresh token" | "session expired, please login again"),
                ) => self.revoke("session_revoked"),
                (StatusCode::FORBIDDEN, Some("账号已被禁用")) => self.revoke("disabled"),
                _ => {}
            }
            return Err("无法刷新登录凭据".into());
        }
        let access = data["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("无效访问凭据")?;
        let refresh = data["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("无效刷新凭据")?;
        if data["user"]["id"] != self.account.user_id {
            return Err("刷新凭据与账号不匹配".into());
        }
        let updated = Credentials {
            access: access.into(),
            refresh: refresh.into(),
            user: data["user"].clone(),
        };
        let view = self.view.lock().unwrap();
        if self.stopped() {
            return Err("会话已关闭".into());
        }
        self.store.rotate(&self.account, &self.login, &updated)?;
        *auth = updated.clone();
        view.emit(json!({"event":"access","access":auth.access}));
        Ok(updated)
    }

    // 直接对比这次请求使用的令牌。慢请求收到 401 时，其他连接可能已完成轮换。
    async fn authenticated(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        timeout: Duration,
    ) -> Result<Response, String> {
        let access = self.auth.lock().await.access.clone();
        let response = self
            .fetch(method.clone(), path, body.clone(), &access, timeout)
            .await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let next = self.refresh(&access).await?;
        self.fetch(method, path, body, &next.access, timeout).await
    }

    pub(super) async fn get(&self, path: &str) -> Result<Value, String> {
        self.json_request(Method::GET, path, None).await
    }

    pub(super) async fn json_request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<Value, String> {
        let response = self
            .authenticated(method, path, body, Duration::from_secs(10))
            .await?;
        let status = response.status();
        let data = response.json::<Value>().await.map_err(|_| "响应无效")?;
        if status == StatusCode::UNAUTHORIZED && data["error"].is_string() {
            self.revoke("session_revoked")
        }
        if status == StatusCode::FORBIDDEN && data["error"] == "账号已被禁用" {
            self.revoke("disabled")
        }
        if !status.is_success() {
            return Err(status.as_u16().to_string());
        }
        Ok(data)
    }
}

#[derive(Serialize)]
pub struct JsonResponse {
    status: u16,
    body: String,
    grant_version: Option<String>,
}

#[tauri::command]
pub async fn native_request(
    core: State<'_, Core>,
    id: String,
    path: String,
    method: String,
    body: Option<String>,
    timeout_ms: u64,
) -> Result<JsonResponse, String> {
    let s = core.current(&id)?;
    let method = match method.as_str() {
        "GET" => Method::GET,
        "DELETE" => Method::DELETE,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        _ => return Err("不支持的请求方法".into()),
    };
    let res = s
        .authenticated(method, &path, body, Duration::from_millis(timeout_ms))
        .await?;
    let status = res.status().as_u16();
    let grant_version = res
        .headers()
        .get("x-grant-version")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = res.text().await.map_err(|e| e.without_url().to_string())?;
    if s.stopped() {
        return Err("会话已关闭".into());
    }
    Ok(JsonResponse {
        status,
        body,
        grant_version,
    })
}

#[tauri::command]
pub async fn native_refresh(
    core: State<'_, Core>,
    id: String,
    access: String,
) -> Result<String, String> {
    Ok(core.current(&id)?.refresh(&access).await?.access.clone())
}
