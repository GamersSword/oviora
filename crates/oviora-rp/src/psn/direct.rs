//! Direct PSN mode (the lease gave this PC the console owner's token: the user's own PS5): the PSN
//! requests go to Sony with the token, the push notifications come over Sony's websocket
//! (`websocket_thread_func`), as holepunch.c does without a relay.

use std::time::Duration;

use zeroize::Zeroizing;

const SESSION_CREATE_URL: &str = "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions";
const SESSION_VIEW_URL: &str = "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions?view=v1.0";
const SESSION_COMMAND_URL: &str = "https://web.np.playstation.com/api/cloudAssistedNavigation/v2/users/me/commands";
const WS_FQDN_API_URL: &str = "https://mobile-pushcl.np.communication.playstation.net/np/serveraddr?version=2.1&fields=keepAliveStatus&keepAliveStatusType=3";

pub struct DirectPsn {
    token: Zeroizing<String>,
    client: reqwest::Client,
}

impl DirectPsn {
    pub fn new(token: &str) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .dns_resolver(std::sync::Arc::new(super::names::Names))
            .build().unwrap_or_default();
        Self { token: Zeroizing::new(token.to_owned()), client }
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token.as_str())
    }

    /// One PSN request by the relay's op name: (HTTP status, body), `None` when Sony was not reached.
    pub async fn http(&self, op: &str, session_id: Option<&str>, body: Option<&str>) -> Option<(i32, String)> {
        let sid = session_id.unwrap_or("");
        let json = "application/json; charset=utf-8";
        let req = match op {
            "create" => self.client.post(SESSION_CREATE_URL).header("Content-Type", json).body(body.unwrap_or("").to_owned()),
            "view" => self.client.get(SESSION_VIEW_URL).header("X-PSN-SESSION-MANAGER-SESSION-IDS", sid),
            "check" => self.client.get(SESSION_CREATE_URL).header("X-PSN-SESSION-MANAGER-SESSION-IDS", sid),
            "command" => self
                .client
                .post(SESSION_COMMAND_URL)
                .header("Content-Type", json)
                .header("User-Agent", "RpNetHttpUtilImpl")
                .body(body.unwrap_or("").to_owned()),
            "message" => self
                .client
                .post(format!("{SESSION_CREATE_URL}/{sid}/sessionMessage"))
                .header("Content-Type", json)
                .body(body.unwrap_or("").to_owned()),
            "leave" => self.client.delete(format!("{SESSION_CREATE_URL}/{sid}/members/me")).header("Content-Type", json),
            _ => return None,
        };
        let resp = req.header("Authorization", self.bearer()).send().await.ok()?;
        let status = resp.status().as_u16() as i32;
        let text = resp.text().await.unwrap_or_default();
        Some((status, text))
    }

    /// `get_websocket_fqdn`.
    pub async fn ws_fqdn(&self) -> Option<String> {
        let r = self.client.get(WS_FQDN_API_URL).header("Authorization", self.bearer()).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        let j: serde_json::Value = serde_json::from_str(&r.text().await.ok()?).ok()?;
        j.get("fqdn").and_then(|v| v.as_str()).map(str::to_owned)
    }

    /// Opens Sony's push notification websocket with the official client's headers.
    pub async fn connect_ws(
        &self,
        fqdn: &str,
    ) -> Option<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("wss://{fqdn}/np/pushNotification").into_client_request().ok()?;
        let h = req.headers_mut();
        let mut put = |k: &'static str, v: &str| {
            if let Ok(v) = v.parse() {
                h.insert(k, v);
            }
        };
        put("Authorization", &self.bearer());
        put("Sec-WebSocket-Protocol", "np-pushpacket");
        put("User-Agent", "WebSocket++/0.8.2");
        put("X-PSN-APP-TYPE", "REMOTE_PLAY");
        put("X-PSN-APP-VER", "RemotePlay/1.0");
        put("X-PSN-KEEP-ALIVE-STATUS-TYPE", "3");
        put("X-PSN-OS-VER", "Windows/10.0");
        put("X-PSN-PROTOCOL-VERSION", "2.1");
        put("X-PSN-RECONNECTION", "false");
        let fut = async {
            let tcp = super::names::connect(fqdn, 443).await?;
            tokio_tungstenite::client_async_tls(req, tcp).await.ok()
        };
        match tokio::time::timeout(Duration::from_secs(30), fut).await {
            Ok(Some((ws, _))) => Some(ws),
            _ => None,
        }
    }
}
