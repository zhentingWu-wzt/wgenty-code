//! 飞书 HTTP 端点：握手 URL、tenant token、bot open_id。

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};

/// 飞书 Open API 默认 base URL。
pub const DEFAULT_API_BASE: &str = "https://open.feishu.cn";

/// token 提前刷新窗口：离过期不足这么多秒就重新获取。
const TOKEN_REFRESH_MARGIN_SECS: u64 = 300;

/// `ClientConfig` 缺省值（平台未回传对应字段时使用）。
const DEFAULT_PING_INTERVAL_SECS: u64 = 15;
const DEFAULT_RECONNECT_INTERVAL_SECS: u64 = 30;
const DEFAULT_RECONNECT_NONCE_SECS: u64 = 5;

/// 握手端点返回的长连接参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeishuEndpoint {
    pub url: String,
    pub ping_interval_secs: u64,
    pub reconnect_count: i32,
    pub reconnect_interval_secs: u64,
    pub reconnect_nonce_secs: u64,
    pub service_id: i32,
}

/// 解析凭证引用：`env:NAME` / `file:<path>` / 裸字符串（按环境变量名解析）。
///
/// `file:` 形式支持前导 `~/`（或裸 `~`）展开成 [`crate::utils::home_dir`] ——
/// 文档里的示例就是 `file:~/.wgenty-code/secrets/feishu_app_id`。
///
/// 错误消息里只带 `reference`，**不含** secret 值。
pub fn resolve_ref(reference: &str) -> anyhow::Result<String> {
    if let Some(name) = reference.strip_prefix("env:") {
        return env_value(name, reference);
    }
    if let Some(path) = reference.strip_prefix("file:") {
        let content = std::fs::read_to_string(expand_tilde(path))
            .with_context(|| format!("credential ref {reference}: cannot read secret file"))?;
        let trimmed = content.trim_end_matches(['\n', '\r']).to_string();
        if trimmed.is_empty() {
            bail!("credential ref {reference}: secret file is empty");
        }
        return Ok(trimmed);
    }
    // 裸字符串：按环境变量名解析。
    env_value(reference, reference)
}

/// 展开前导 `~`（仅 `file:` 形式调用）：`~/x` 与裸 `~` 走
/// [`crate::utils::home_dir`]，其余路径原样返回（中间出现 `~` 不展开）。
fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        return crate::utils::home_dir().join(rest);
    }
    if path == "~" {
        return crate::utils::home_dir();
    }
    std::path::PathBuf::from(path)
}

fn env_value(name: &str, reference: &str) -> anyhow::Result<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Ok(v),
        Ok(_) => bail!("credential ref {reference}: environment variable is empty"),
        Err(_) => bail!("credential ref {reference}: environment variable is not set"),
    }
}

pub struct FeishuHttp {
    base_url: String,
    client: reqwest::Client,
    token_cache: tokio::sync::Mutex<Option<CachedToken>>,
}

struct CachedToken {
    app_id: String,
    token: String,
    expires_at: Instant,
}

impl FeishuHttp {
    pub fn new(api_base: Option<String>) -> Self {
        Self::with_base(api_base.unwrap_or_else(|| DEFAULT_API_BASE.to_string()))
    }

    /// 测试注入：直接指定 base URL（假 HTTP 服务器）。
    pub fn with_base(base: impl Into<String>) -> Self {
        let base_url = base.into().trim_end_matches('/').to_string();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url,
            client,
            token_cache: tokio::sync::Mutex::new(None),
        }
    }

    /// 握手：换取长连接 URL 与 `ClientConfig`。
    pub async fn fetch_endpoint(
        &self,
        app_id: &str,
        app_secret: &str,
    ) -> anyhow::Result<FeishuEndpoint> {
        let url = format!("{}/callback/ws/endpoint", self.base_url);
        let resp = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("locale", "zh")
            .json(&serde_json::json!({"AppID": app_id, "AppSecret": app_secret}))
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;
        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("POST {url}: response is not JSON (status {status})"))?;
        let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            let msg = body.get("msg").and_then(|m| m.as_str()).unwrap_or("");
            bail!("feishu endpoint handshake failed: code {code}, msg {msg}");
        }
        let data = body
            .get("data")
            .ok_or_else(|| anyhow!("feishu endpoint response missing `data`"))?;
        let ws_url = data
            .get("URL")
            .and_then(|u| u.as_str())
            .ok_or_else(|| anyhow!("feishu endpoint response missing `data.URL`"))?
            .to_string();
        let cfg = data.get("ClientConfig");
        let field =
            |name: &str| -> Option<i64> { cfg.and_then(|c| c.get(name)).and_then(|v| v.as_i64()) };
        Ok(FeishuEndpoint {
            ping_interval_secs: field("PingInterval")
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(DEFAULT_PING_INTERVAL_SECS),
            reconnect_count: field("ReconnectCount")
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(0),
            reconnect_interval_secs: field("ReconnectInterval")
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(DEFAULT_RECONNECT_INTERVAL_SECS),
            reconnect_nonce_secs: field("ReconnectNonce")
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(DEFAULT_RECONNECT_NONCE_SECS),
            service_id: query_param_i32(&ws_url, "service_id").unwrap_or(0),
            url: ws_url,
        })
    }

    /// 取 tenant access token（带缓存，过期前 300s 重新获取）。
    pub async fn tenant_token(&self, app_id: &str, app_secret: &str) -> anyhow::Result<String> {
        {
            let cache = self.token_cache.lock().await;
            if let Some(cached) = cache.as_ref() {
                if cached.app_id == app_id && Instant::now() < cached.expires_at {
                    return Ok(cached.token.clone());
                }
            }
        }
        let url = format!(
            "{}/open-apis/auth/v3/tenant_access_token/internal",
            self.base_url
        );
        let resp = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({"app_id": app_id, "app_secret": app_secret}))
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;
        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("POST {url}: response is not JSON (status {status})"))?;
        let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            let msg = body.get("msg").and_then(|m| m.as_str()).unwrap_or("");
            bail!("feishu tenant_access_token failed: code {code}, msg {msg}");
        }
        let token = body
            .get("tenant_access_token")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("feishu tenant_access_token response missing token"))?
            .to_string();
        let expire = body.get("expire").and_then(|e| e.as_u64()).unwrap_or(0);
        let ttl = Duration::from_secs(expire.saturating_sub(TOKEN_REFRESH_MARGIN_SECS));
        let mut cache = self.token_cache.lock().await;
        *cache = Some(CachedToken {
            app_id: app_id.to_string(),
            token: token.clone(),
            expires_at: Instant::now() + ttl,
        });
        Ok(token)
    }

    /// 取 bot 自己的 open_id（用于 @ 判定）；失败返回 Err，由调用方降级。
    pub async fn fetch_bot_open_id(
        &self,
        app_id: &str,
        app_secret: &str,
    ) -> anyhow::Result<String> {
        let token = self.tenant_token(app_id, app_secret).await?;
        let url = format!("{}/open-apis/bot/v3/info", self.base_url);
        let resp = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .with_context(|| format!("GET {url} failed"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("feishu bot info failed: HTTP {status}");
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("GET {url}: response is not JSON (status {status})"))?;
        let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            let msg = body.get("msg").and_then(|m| m.as_str()).unwrap_or("");
            bail!("feishu bot info failed: code {code}, msg {msg}");
        }
        body.get("bot")
            .and_then(|b| b.get("open_id"))
            .and_then(|o| o.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("feishu bot info response missing `bot.open_id`"))
    }
}

/// 从 URL query 里取一个整型参数（不引入 `url` crate）。
fn query_param_i32(url: &str, name: &str) -> Option<i32> {
    query_param(url, name)?.parse::<i32>().ok()
}

/// 从 URL query 里取一个原始字符串参数（不引入 `url` crate）。
pub fn query_param(url: &str, name: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key != name {
            return None;
        }
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// 假 HTTP 服务器记录下的一次请求。
    #[derive(Debug, Clone)]
    struct RecordedRequest {
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    struct FakeApi {
        base: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        _task: tokio::task::JoinHandle<()>,
    }

    /// 起一个本地假飞书 Open API：`handler` 决定每个请求的 (status, json body)。
    async fn fake_api(
        handler: impl Fn(&RecordedRequest) -> (u16, serde_json::Value) + Send + Sync + 'static,
    ) -> FakeApi {
        use axum::response::IntoResponse;

        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let app = {
            let requests = requests.clone();
            axum::Router::new().fallback(move |req: axum::extract::Request| {
                let requests = requests.clone();
                let handler = handler.clone();
                async move {
                    let path = req.uri().path().to_string();
                    let headers = req
                        .headers()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_string(),
                                v.to_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect::<Vec<_>>();
                    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap_or_default();
                    let recorded = RecordedRequest {
                        path,
                        headers,
                        body: String::from_utf8_lossy(&body).to_string(),
                    };
                    requests.lock().expect("lock").push(recorded.clone());
                    let (status, json) = handler(&recorded);
                    (
                        axum::http::StatusCode::from_u16(status)
                            .unwrap_or(axum::http::StatusCode::OK),
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        json.to_string(),
                    )
                        .into_response()
                }
            })
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeApi {
            base: format!("http://{addr}"),
            requests,
            _task: task,
        }
    }

    /// 假服务器总是回同一个 JSON。
    async fn http_returning(status: u16, body: serde_json::Value) -> (FeishuHttp, FakeApi) {
        let api = fake_api(move |_| (status, body.clone())).await;
        let http = FeishuHttp::with_base(api.base.clone());
        (http, api)
    }

    #[tokio::test]
    async fn resolve_ref_handles_env_file_and_bare_name() {
        std::env::set_var("WGENTY_TEST_FEISHU_SECRET", "s3cr3t");
        assert_eq!(
            resolve_ref("env:WGENTY_TEST_FEISHU_SECRET").unwrap(),
            "s3cr3t"
        );
        assert_eq!(resolve_ref("WGENTY_TEST_FEISHU_SECRET").unwrap(), "s3cr3t"); // 裸名按环境变量
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("secret.txt");
        std::fs::write(&path, "file-secret\n").unwrap();
        assert_eq!(
            resolve_ref(&format!("file:{}", path.display())).unwrap(),
            "file-secret"
        );
        assert!(resolve_ref("env:WGENTY_TEST_FEISHU_MISSING").is_err());
        assert!(resolve_ref(&format!("file:{}", temp.path().join("nope").display())).is_err());
        // 空环境变量视为未设置，且错误消息只带引用名、不带值
        std::env::set_var("WGENTY_TEST_FEISHU_EMPTY", "");
        let err = resolve_ref("env:WGENTY_TEST_FEISHU_EMPTY").unwrap_err();
        assert!(format!("{err:#}").contains("WGENTY_TEST_FEISHU_EMPTY"));
    }

    /// 文档里的示例就是 `file:~/.wgenty-code/secrets/feishu_app_id`：`file:` 形式
    /// 必须把前导 `~/` 展开成 `home_dir()`（`WGENTY_HOME` 覆盖），否则文档示例
    /// 的凭证永远解析不出来、connector 永远不启动。
    ///
    /// `WGENTY_HOME` 是进程级全局变量 → `#[serial_test::serial]`。
    #[test]
    #[serial_test::serial]
    fn resolve_ref_file_expands_a_leading_tilde_against_home_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".wgenty-code").join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("feishu_app_id"), "cli_home_app_id\n").unwrap();

        let previous = std::env::var_os("WGENTY_HOME");
        std::env::set_var("WGENTY_HOME", temp.path());
        let resolved = resolve_ref("file:~/.wgenty-code/secrets/feishu_app_id");
        match previous {
            Some(value) => std::env::set_var("WGENTY_HOME", value),
            None => std::env::remove_var("WGENTY_HOME"),
        }

        assert_eq!(
            resolved.expect("file:~ path must resolve against home_dir()"),
            "cli_home_app_id"
        );
    }

    /// 非 `~` 路径不受影响：绝对路径原样读取，中间夹着 `~` 的路径也不得展开。
    #[test]
    fn resolve_ref_file_leaves_non_tilde_paths_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let abs = temp.path().join("plain.txt");
        std::fs::write(&abs, "plain-secret\n").unwrap();
        assert_eq!(
            resolve_ref(&format!("file:{}", abs.display())).unwrap(),
            "plain-secret"
        );

        // `~` 只在**前导**位置展开：中间出现 `~` 的路径按字面读取。
        let odd_dir = temp.path().join("dir~with~tilde");
        std::fs::create_dir_all(&odd_dir).unwrap();
        let odd = odd_dir.join("secret.txt");
        std::fs::write(&odd, "odd-secret\n").unwrap();
        assert_eq!(
            resolve_ref(&format!("file:{}", odd.display())).unwrap(),
            "odd-secret"
        );
        // 相对路径照旧按字面解析：不存在 → 报错（不 panic、不试图展开）。
        assert!(resolve_ref("file:definitely/not/a/real/relative/secret.txt").is_err());
    }

    #[tokio::test]
    async fn fetch_endpoint_parses_url_client_config_and_rejects_nonzero_code() {
        // 假服务器：POST /callback/ws/endpoint
        let (http, api) = http_returning(
            200,
            serde_json::json!({
                "code": 0,
                "msg": "",
                "data": {
                    "URL": "wss://example.test/ws?device_id=d1&service_id=11",
                    "ClientConfig": {
                        "ReconnectCount": -1,
                        "ReconnectInterval": 7,
                        "ReconnectNonce": 3,
                        "PingInterval": 12
                    }
                }
            }),
        )
        .await;
        let ep = http.fetch_endpoint("app-id", "app-secret").await.unwrap();
        assert_eq!(ep.url, "wss://example.test/ws?device_id=d1&service_id=11");
        assert_eq!(ep.ping_interval_secs, 12);
        assert_eq!(ep.reconnect_interval_secs, 7);
        assert_eq!(ep.reconnect_nonce_secs, 3);
        assert_eq!(ep.reconnect_count, -1);
        assert_eq!(ep.service_id, 11); // 从 URL query 的 service_id 解析，缺省 0

        // 握手请求的形态：POST /callback/ws/endpoint，locale: zh，body 带 AppID/AppSecret
        {
            let requests = api.requests.lock().unwrap();
            let req = requests.first().expect("one handshake request");
            assert_eq!(req.path, "/callback/ws/endpoint");
            assert_eq!(req.header("locale"), Some("zh"));
            assert!(req
                .header("content-type")
                .unwrap_or_default()
                .starts_with("application/json"));
            let body: serde_json::Value = serde_json::from_str(&req.body).expect("json body");
            assert_eq!(body["AppID"], "app-id");
            assert_eq!(body["AppSecret"], "app-secret");
        }

        // 非 0 code
        let (bad, _bad_api) = http_returning(
            200,
            serde_json::json!({"code": 1000040343i64, "msg": "internal error"}),
        )
        .await;
        let err = bad.fetch_endpoint("a", "b").await.unwrap_err();
        assert!(format!("{err:#}").contains("1000040343"));
    }

    #[tokio::test]
    async fn fetch_endpoint_applies_defaults_when_client_config_is_absent() {
        let (http, _api) = http_returning(
            200,
            serde_json::json!({"code": 0, "data": {"URL": "wss://example.test/ws"}}),
        )
        .await;
        let ep = http.fetch_endpoint("a", "b").await.unwrap();
        assert_eq!(ep.service_id, 0, "service_id 缺省 0");
        assert_eq!(ep.reconnect_interval_secs, 30);
        assert_eq!(ep.ping_interval_secs, 15);
        assert_eq!(ep.reconnect_nonce_secs, 5);
        assert_eq!(ep.reconnect_count, 0);
    }

    #[tokio::test]
    async fn tenant_token_is_cached_until_near_expiry() {
        // 假服务器计数 /open-apis/auth/v3/tenant_access_token/internal 命中次数
        let hits = Arc::new(AtomicUsize::new(0));
        let api = fake_api({
            let hits = hits.clone();
            move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    serde_json::json!({
                        "code": 0,
                        "tenant_access_token": "t-1",
                        "expire": 7200
                    }),
                )
            }
        })
        .await;
        let http = FeishuHttp::with_base(api.base.clone());
        let _ = http.tenant_token("a", "b").await.unwrap();
        let token = http.tenant_token("a", "b").await.unwrap();
        assert_eq!(token, "t-1");
        assert_eq!(hits.load(Ordering::SeqCst), 1); // 缓存命中
        let requests = api.requests.lock().unwrap();
        let req = requests.first().expect("one token request");
        assert_eq!(req.path, "/open-apis/auth/v3/tenant_access_token/internal");
        let body: serde_json::Value = serde_json::from_str(&req.body).expect("json body");
        assert_eq!(body["app_id"], "a");
        assert_eq!(body["app_secret"], "b");
    }

    #[tokio::test]
    async fn token_within_the_refresh_window_is_refetched() {
        // expire <= 300s 的 token 立即视为将过期，每次调用都重新取
        let hits = Arc::new(AtomicUsize::new(0));
        let api = fake_api({
            let hits = hits.clone();
            move |_| {
                let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    200,
                    serde_json::json!({
                        "code": 0,
                        "tenant_access_token": format!("t-{n}"),
                        "expire": 60
                    }),
                )
            }
        })
        .await;
        let http = FeishuHttp::with_base(api.base.clone());
        assert_eq!(http.tenant_token("a", "b").await.unwrap(), "t-1");
        assert_eq!(http.tenant_token("a", "b").await.unwrap(), "t-2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn tenant_token_surfaces_nonzero_code() {
        let (http, _api) = http_returning(
            200,
            serde_json::json!({"code": 10003, "msg": "invalid app_secret"}),
        )
        .await;
        let err = http.tenant_token("a", "b").await.unwrap_err();
        assert!(format!("{err:#}").contains("10003"));
    }

    #[tokio::test]
    async fn bot_info_failure_is_err_so_caller_can_degrade() {
        // 假服务器回 500
        let (http, _api) = http_returning(500, serde_json::json!({"error": "boom"})).await;
        assert!(http.fetch_bot_open_id("a", "b").await.is_err());
    }

    #[tokio::test]
    async fn bot_open_id_is_read_from_the_bot_info_endpoint() {
        let api = fake_api(|req| match req.path.as_str() {
            "/open-apis/auth/v3/tenant_access_token/internal" => (
                200,
                serde_json::json!({"code": 0, "tenant_access_token": "t-1", "expire": 7200}),
            ),
            "/open-apis/bot/v3/info" => (
                200,
                serde_json::json!({"code": 0, "bot": {"open_id": "ou_bot"}}),
            ),
            _ => (404, serde_json::json!({"code": 404})),
        })
        .await;
        let http = FeishuHttp::with_base(api.base.clone());
        assert_eq!(http.fetch_bot_open_id("a", "b").await.unwrap(), "ou_bot");
        let requests = api.requests.lock().unwrap();
        let bot_req = requests
            .iter()
            .find(|r| r.path == "/open-apis/bot/v3/info")
            .expect("bot info request");
        assert_eq!(bot_req.header("authorization"), Some("Bearer t-1"));
    }

    #[test]
    fn new_strips_the_trailing_slash_and_falls_back_to_the_default_base() {
        let http = FeishuHttp::new(Some("https://open.feishu.cn/".into()));
        assert_eq!(http.base_url, "https://open.feishu.cn");
        let http = FeishuHttp::new(None);
        assert_eq!(http.base_url, DEFAULT_API_BASE);
    }
}
