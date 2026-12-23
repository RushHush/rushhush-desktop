//! Native async REST API and WebSocket signaling client for RushHush Server.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::commands::MeshTicketInput;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub registration_mode: String,
    #[serde(default)]
    pub allow_guest: bool,
    #[serde(default)]
    pub default_transport_mode: String,
    #[serde(default)]
    pub p2p_enabled: bool,
    #[serde(default)]
    pub sfu_enabled: bool,
    #[serde(default)]
    pub game_lan_enabled: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Effective plugin registry `index.json` URL advertised by the server
    /// (empty / omitted falls back to the built-in official registry).
    #[serde(default)]
    pub plugin_registry_url: Option<String>,
    /// Custom Ed25519 public keys (bare padded standard Base64 of 32 bytes)
    /// advertised by the server. Requires explicit user confirmation on first use.
    #[serde(default)]
    pub plugin_trusted_keys: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub role: String,
    #[serde(default)]
    pub is_guest: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenPair {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResponse {
    pub user: User,
    pub tokens: TokenPair,
}

/// Only `kind: "web-extension"` plugins are permitted in `Channel.roomPlugins`
/// (`specs/plugin-bridge-sdk.md` §8.1).
pub const ROOM_PLUGIN_KIND_WEB_EXTENSION: &str = "web-extension";

/// Channel-level room plugin declaration (`Channel.roomPlugins`, spec §8.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomPlugin {
    pub id: String,
    pub kind: String,
    pub version: String,
    /// Optional pre-download copy of `manifest.permissions`.
    /// Preserves omitted (`None`) vs explicitly declared empty (`Some(vec![])`)
    /// so declaration consistency checks behave accurately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn default_p2p_max_peers() -> u32 {
    6
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: String, // voice | text | category
    #[serde(default)]
    pub user_limit: u32,
    #[serde(default)]
    pub position: i32,
    #[serde(default)]
    pub transport_mode: String,
    #[serde(default = "default_p2p_max_peers")]
    pub p2p_max_peers: u32,
    #[serde(default)]
    pub audio_profile: String,
    #[serde(default)]
    pub has_password: bool,
    /// Channel-declared sandboxed `web-extension` plugins (spec §8).
    /// Non-`web-extension` and malformed entries are defensively ignored with a warning.
    #[serde(
        default,
        deserialize_with = "crate::plugin_room::deserialize_channel_room_plugins"
    )]
    pub room_plugins: Vec<RoomPlugin>,
}

impl Channel {
    /// Defensively clears `room_plugins` on `category` channels (spec §8.2 #4).
    pub(crate) fn sanitize_room_plugins(&mut self) {
        if self.kind == "category" && !self.room_plugins.is_empty() {
            eprintln!(
                "[room-plugins] WARN: ignoring {} roomPlugins declared on category channel {:?}",
                self.room_plugins.len(),
                self.id
            );
            self.room_plugins.clear();
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateChannelRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub user_limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub transport_mode: String,
    pub p2p_max_peers: u32,
    pub audio_profile: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChannelRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_limit: Option<u32>,
    /// None = keep existing password; Some("") = clear password; Some(pw) = set/reset password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p2p_max_peers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_profile: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceMemberState {
    pub user_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
    #[serde(default)]
    pub server_muted: bool,
    #[serde(default)]
    pub active_transport: String,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub audio_tier: Option<String>,
    #[serde(default)]
    pub audio_bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub virtual_ipv4: Option<String>,
    #[serde(default)]
    pub audio_port: Option<u16>,
    #[serde(default)]
    pub game_lan_active: bool,
    #[serde(default)]
    pub game_lan_channel_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub uploader_id: String,
    pub filename: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub is_image: bool,
    pub url: String,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresignRequest {
    pub filename: String,
    pub content_type: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresignResponse {
    pub mode: String, // "direct" | "proxy"
    #[serde(default)]
    pub attachment_id: Option<String>,
    #[serde(default)]
    pub method: Option<String>, // "PUT" | "POST"
    #[serde(default)]
    pub upload_url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub form_fields: HashMap<String, String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: String,
    pub channel_id: String,
    pub author_id: String,
    pub author_display_name: String,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub created_at: String,
}

/// Logical media stream kind matching `rushhush-server/internal/protocol/types.go`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaStreamKind {
    Audio,
    ScreenVideo,
    ScreenAudio,
}

impl MediaStreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::ScreenVideo => "screen_video",
            Self::ScreenAudio => "screen_audio",
        }
    }

    pub fn is_screen(self) -> bool {
        matches!(self, Self::ScreenVideo | Self::ScreenAudio)
    }
}

/// Published room media stream state carried by `media.state` WebSocket events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStreamState {
    pub user_id: String,
    pub stream_kind: MediaStreamKind,
    pub track_id: String,
    pub stream_id: String,
    #[serde(default)]
    pub source_track_id: Option<String>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub forwarding: bool,
    #[serde(default)]
    pub started_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IceServerConfig {
    #[serde(default)]
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcCredentials {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub room_name: String,
    #[serde(default)]
    pub ice_servers: Vec<IceServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinChannelResponse {
    pub channel_id: String,
    pub initial_transport: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub rtc: RtcCredentials,
    #[serde(default)]
    pub mesh_ticket: Option<MeshTicketInput>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn transfer_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn normalize_base(base: &str) -> String {
    base.trim().trim_end_matches('/').to_string()
}

pub fn allowed_attachment_extensions() -> &'static [&'static str] {
    &["png", "jpg", "jpeg", "gif", "webp", "txt", "pdf", "zip"]
}

pub fn is_allowed_attachment_filename(filename: &str) -> bool {
    let Some(ext) = Path::new(filename).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    allowed_attachment_extensions().contains(&lower.as_str())
}

pub fn guess_content_type(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" => "text/plain; charset=utf-8",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn parse_origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = match scheme_lc.as_str() {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        _ => return None,
    };
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_open.split_once(']')?;
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().ok()?
        } else {
            default_port
        };
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        (h.to_ascii_lowercase(), port)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };
    Some((scheme_lc, host, port))
}

fn same_origin(base: &str, target: &str) -> bool {
    matches!((parse_origin(base), parse_origin(target)), (Some(a), Some(b)) if a == b)
}

fn resolve_server_url(base_url: &str, url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("{}{}", normalize_base(base_url), trimmed)
    } else {
        format!("{}/{}", normalize_base(base_url), trimmed)
    }
}

fn append_query_param(url: &str, key: &str, value: &str) -> String {
    let (before_frag, frag) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (path, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };
    let mut out = if let Some(q) = query {
        let prefix = format!("{key}=");
        if q.split('&').any(|pair| pair.starts_with(&prefix)) {
            before_frag.to_string()
        } else if q.is_empty() {
            format!("{path}?{key}={value}")
        } else {
            format!("{before_frag}&{key}={value}")
        }
    } else {
        format!("{path}?{key}={value}")
    };
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

async fn parse_json<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T, String> {
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("读取响应失败: {e}"))?;
    if !status.is_success() {
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
            if !err.code.is_empty() {
                return Err(err.code);
            }
        }
        return Err(format!("HTTP {}: {}", status.as_u16(), text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| format!("JSON 解析失败: {e}"))
}

pub async fn fetch_server_info(base_url: String) -> Result<ServerInfo, String> {
    let url = format!("{}/api/v1/server/info", normalize_base(&base_url));
    let resp = http_client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("连接服务器失败: {e}"))?;
    parse_json(resp).await
}

pub async fn guest_login(
    base_url: String,
    display_name: String,
    invite_code: String,
) -> Result<AuthResponse, String> {
    let url = format!("{}/api/v1/auth/guest", normalize_base(&base_url));
    let mut body = serde_json::json!({
        "displayName": display_name,
        "platform": "desktop"
    });
    if !invite_code.trim().is_empty() {
        body["inviteCode"] = serde_json::Value::String(invite_code.trim().to_string());
    }
    let resp = http_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("访客登录失败: {e}"))?;
    parse_json(resp).await
}

pub async fn password_login(
    base_url: String,
    username: String,
    password: String,
) -> Result<AuthResponse, String> {
    let url = format!("{}/api/v1/auth/login", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .json(&serde_json::json!({
            "username": username,
            "password": password,
            "platform": "desktop",
            "deviceName": "RushHush Iced"
        }))
        .send()
        .await
        .map_err(|e| format!("账号登录失败: {e}"))?;
    parse_json(resp).await
}

pub async fn register_account(
    base_url: String,
    username: String,
    display_name: String,
    password: String,
    invite_code: String,
) -> Result<AuthResponse, String> {
    let url = format!("{}/api/v1/auth/register", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .json(&serde_json::json!({
            "username": username,
            "displayName": display_name,
            "password": password,
            "inviteCode": invite_code,
            "platform": "desktop",
            "deviceName": "RushHush Iced"
        }))
        .send()
        .await
        .map_err(|e| format!("注册失败: {e}"))?;
    parse_json(resp).await
}

pub async fn refresh_access_token(
    base_url: String,
    refresh_token: String,
) -> Result<TokenPair, String> {
    let url = format!("{}/api/v1/auth/refresh", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .json(&serde_json::json!({
            "refreshToken": refresh_token
        }))
        .send()
        .await
        .map_err(|e| format!("刷新登录失败: {e}"))?;
    parse_json(resp).await
}

pub async fn list_messages(
    base_url: String,
    token: String,
    channel_id: String,
) -> Result<(String, Vec<ChatMessage>), String> {
    let url = format!(
        "{}/api/v1/channels/{}/messages?limit=50",
        normalize_base(&base_url),
        channel_id
    );
    let resp = http_client()
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("加载消息失败: {e}"))?;
    #[derive(Deserialize)]
    struct Res {
        messages: Vec<ChatMessage>,
    }
    let parsed: Res = parse_json(resp).await?;
    Ok((channel_id, parsed.messages))
}

pub async fn send_message(
    base_url: String,
    token: String,
    channel_id: String,
    content: String,
    attachment_ids: Vec<String>,
) -> Result<ChatMessage, String> {
    let url = format!(
        "{}/api/v1/channels/{}/messages",
        normalize_base(&base_url),
        channel_id
    );
    let mut body = serde_json::json!({ "content": content });
    if !attachment_ids.is_empty() {
        body["attachmentIds"] = serde_json::json!(attachment_ids);
    }
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("发送消息失败: {e}"))?;
    parse_json(resp).await
}

pub async fn upload_attachment(
    base_url: String,
    token: String,
    channel_id: String,
    file_path: std::path::PathBuf,
) -> Result<Attachment, String> {
    let (filename, bytes) = tokio::task::spawn_blocking(move || {
        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "无效的文件名".to_string())?;
        let bytes = std::fs::read(&file_path)
            .map_err(|e| format!("读取文件失败 ({filename}): {e}"))?;
        if bytes.is_empty() {
            return Err(format!("文件为空，无法上传：{filename}"));
        }
        Ok::<(String, Vec<u8>), String>((filename, bytes))
    })
    .await
    .map_err(|e| format!("读取文件任务异常: {e}"))??;

    if !is_allowed_attachment_filename(&filename) {
        return Err(format!(
            "不支持的文件类型：{filename}（允许：{}）",
            allowed_attachment_extensions().join(", ")
        ));
    }

    let content_type = guess_content_type(&filename).to_string();
    let size = bytes.len() as u64;
    let base = normalize_base(&base_url);
    let client = transfer_http_client();

    // Step 1: Presign request
    let presign_url = format!("{base}/api/v1/channels/{channel_id}/attachments/presign");
    let presign_req = PresignRequest {
        filename: filename.clone(),
        content_type: content_type.clone(),
        size,
        sha256: None,
    };
    let presign_resp = client
        .post(&presign_url)
        .bearer_auth(&token)
        .json(&presign_req)
        .send()
        .await
        .map_err(|e| format!("申请上传凭证失败: {e}"))?;
    let presign: PresignResponse = parse_json(presign_resp).await?;

    if presign.mode.eq_ignore_ascii_case("direct") {
        let attachment_id = presign
            .attachment_id
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "直传响应缺少 attachmentId".to_string())?;
        if presign.upload_url.trim().is_empty() {
            return Err("直传响应缺少 uploadUrl".to_string());
        }
        let method = presign
            .method
            .unwrap_or_else(|| "PUT".to_string())
            .to_ascii_uppercase();

        let upload_resp = if method == "POST" {
            let mut form = reqwest::multipart::Form::new();
            for (k, v) in presign.form_fields {
                form = form.text(k, v);
            }
            let part = reqwest::multipart::Part::bytes(bytes)
                .file_name(filename.clone())
                .mime_str(&content_type)
                .map_err(|e| format!("构建上传表单失败: {e}"))?;
            // File field must be appended last for OSS/S3 PostObject compatibility.
            form = form.part("file", part);

            let mut req = client.post(&presign.upload_url).multipart(form);
            for (k, v) in presign.headers {
                let kl = k.to_ascii_lowercase();
                if kl == "content-type" || kl == "content-length" || kl == "host" {
                    continue;
                }
                req = req.header(k, v);
            }
            req.send()
                .await
                .map_err(|e| format!("直传文件 (POST) 失败: {e}"))?
        } else {
            let mut req = client.put(&presign.upload_url);
            let mut has_ct = false;
            for (k, v) in presign.headers {
                let kl = k.to_ascii_lowercase();
                if kl == "content-length" || kl == "host" {
                    continue;
                }
                if kl == "content-type" {
                    has_ct = true;
                }
                req = req.header(k, v);
            }
            if !has_ct {
                req = req.header(reqwest::header::CONTENT_TYPE, &content_type);
            }
            req.body(bytes)
                .send()
                .await
                .map_err(|e| format!("直传文件 (PUT) 失败: {e}"))?
        };

        let status = upload_resp.status();
        if !status.is_success() {
            let text = upload_resp.text().await.unwrap_or_default();
            return Err(format!("对象存储直传失败 (HTTP {}): {}", status.as_u16(), text));
        }

        // Step 3: Confirm direct upload completion
        let complete_url =
            format!("{base}/api/v1/channels/{channel_id}/attachments/{attachment_id}/complete");
        let complete_resp = client
            .post(&complete_url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| format!("确认上传完成失败: {e}"))?;
        parse_json(complete_resp).await
    } else {
        // Proxy multipart fallback
        let proxy_target = if presign.upload_url.trim().is_empty() {
            format!("{base}/api/v1/channels/{channel_id}/attachments")
        } else {
            resolve_server_url(&base, &presign.upload_url)
        };
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename)
            .mime_str(&content_type)
            .map_err(|e| format!("构建上传表单失败: {e}"))?;
        let form = reqwest::multipart::Form::new().part("file", part);
        let mut req = client.post(&proxy_target).multipart(form);
        if same_origin(&base, &proxy_target) && !token.is_empty() {
            req = req.bearer_auth(&token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("上传附件失败: {e}"))?;
        parse_json(resp).await
    }
}

pub async fn download_attachment(
    base_url: String,
    token: String,
    url: String,
    thumb: bool,
) -> Result<Vec<u8>, String> {
    let base = normalize_base(&base_url);
    let mut full_url = resolve_server_url(&base, &url);
    if thumb {
        full_url = append_query_param(&full_url, "thumb", "1");
    }
    let client = transfer_http_client();
    let mut req = client.get(&full_url);
    if !token.is_empty() && same_origin(&base, &full_url) {
        req = req.bearer_auth(&token);
    }
    // Note: reqwest follows 302 Found by default and strips Authorization on cross-host redirects.
    let resp = req
        .send()
        .await
        .map_err(|e| format!("下载附件失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
        }
        return Err(format!("下载附件失败: HTTP {}", status.as_u16()));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("读取附件内容失败: {e}"))
}

pub async fn list_channels(base_url: String, token: String) -> Result<Vec<Channel>, String> {
    let url = format!("{}/api/v1/channels", normalize_base(&base_url));
    let resp = http_client()
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("获取频道列表失败: {e}"))?;
    #[derive(Deserialize)]
    struct Res {
        channels: Vec<Channel>,
    }
    let mut parsed: Res = parse_json(resp).await?;
    for ch in &mut parsed.channels {
        ch.sanitize_room_plugins();
    }
    Ok(parsed.channels)
}

pub async fn create_channel(
    base_url: String,
    token: String,
    req: CreateChannelRequest,
) -> Result<Channel, String> {
    let url = format!("{}/api/v1/channels", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("创建频道失败: {e}"))?;
    let mut ch: Channel = parse_json(resp).await?;
    ch.sanitize_room_plugins();
    Ok(ch)
}

pub async fn update_channel(
    base_url: String,
    token: String,
    channel_id: String,
    req: UpdateChannelRequest,
) -> Result<Channel, String> {
    let url = format!("{}/api/v1/channels/{}", normalize_base(&base_url), channel_id);
    let resp = http_client()
        .patch(&url)
        .bearer_auth(&token)
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("更新频道失败: {e}"))?;
    let mut ch: Channel = parse_json(resp).await?;
    ch.sanitize_room_plugins();
    Ok(ch)
}

pub async fn delete_channel(
    base_url: String,
    token: String,
    channel_id: String,
) -> Result<String, String> {
    let url = format!("{}/api/v1/channels/{}", normalize_base(&base_url), channel_id);
    let resp = http_client()
        .delete(&url)
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("删除频道失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
        }
        return Err(format!("HTTP {}: {}", status.as_u16(), text));
    }
    Ok(channel_id)
}

pub async fn join_channel(
    base_url: String,
    token: String,
    channel_id: String,
    privacy_relay_only: bool,
    password: Option<String>,
    capabilities: Vec<String>,
) -> Result<JoinChannelResponse, String> {
    let url = format!(
        "{}/api/v1/channels/{}/join",
        normalize_base(&base_url),
        channel_id
    );
    let supports_p2p = capabilities.iter().any(|c| c == "mesh.easytier");
    let mut body = serde_json::json!({
        "privacyRelayOnly": privacy_relay_only,
        "capabilities": {
            "supportsEasyTierP2p": supports_p2p,
            "features": capabilities,
            "platform": "desktop"
        }
    });
    if let Some(pw) = password {
        if !pw.is_empty() {
            body["password"] = serde_json::Value::String(pw);
        }
    }
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("加入频道失败: {e}"))?;
    parse_json(resp).await
}

pub async fn leave_channel(
    base_url: String,
    token: String,
    channel_id: String,
) -> Result<(), String> {
    let url = format!(
        "{}/api/v1/channels/{}/leave",
        normalize_base(&base_url),
        channel_id
    );
    let _ = http_client()
        .post(&url)
        .bearer_auth(&token)
        .send()
        .await;
    Ok(())
}

pub async fn join_game_lan(
    base_url: String,
    token: String,
    channel_id: String,
    relay_only: bool,
) -> Result<MeshTicketInput, String> {
    let url = format!(
        "{}/api/v1/channels/{}/game-lan/join",
        normalize_base(&base_url),
        channel_id
    );
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&serde_json::json!({ "relayOnly": relay_only }))
        .send()
        .await
        .map_err(|e| format!("获取游戏联机票据失败: {e}"))?;
    parse_json(resp).await
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUpdateUserRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banned: Option<bool>,
}

pub async fn mute_member(
    base_url: String,
    token: String,
    channel_id: String,
    user_id: String,
    server_muted: bool,
) -> Result<(String, String, bool), String> {
    let url = format!("{}/api/v1/moderation/mute", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "channelId": channel_id,
            "userId": user_id,
            "serverMuted": server_muted
        }))
        .send()
        .await
        .map_err(|e| format!("静音操作失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
        }
        return Err(format!("静音操作失败: HTTP {}", text));
    }
    Ok((channel_id, user_id, server_muted))
}

pub async fn kick_member(
    base_url: String,
    token: String,
    channel_id: String,
    user_id: String,
) -> Result<(), String> {
    let url = format!("{}/api/v1/moderation/kick", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "channelId": channel_id,
            "userId": user_id,
            "reason": "admin_kick"
        }))
        .send()
        .await
        .map_err(|e| format!("移出频道失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
        }
        return Err(format!("移出频道失败: {}", text));
    }
    Ok(())
}

pub async fn move_member(
    base_url: String,
    token: String,
    channel_id: String,
    target_channel_id: String,
    user_id: String,
) -> Result<(), String> {
    let url = format!("{}/api/v1/moderation/move", normalize_base(&base_url));
    let resp = http_client()
        .post(&url)
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "channelId": channel_id,
            "targetChannelId": target_channel_id,
            "userId": user_id
        }))
        .send()
        .await
        .map_err(|e| format!("移动成员失败: {e}"))?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<ApiErrorBody>(&text) {
            if !err.message.is_empty() {
                return Err(err.message);
            }
        }
        return Err(format!("移动成员失败: {}", text));
    }
    Ok(())
}

pub async fn admin_update_user(
    base_url: String,
    token: String,
    user_id: String,
    req: AdminUpdateUserRequest,
) -> Result<(User, bool), String> {
    let banned_req = req.banned == Some(true);
    let url = format!(
        "{}/api/v1/admin/users/{}",
        normalize_base(&base_url),
        user_id
    );
    let resp = http_client()
        .patch(&url)
        .bearer_auth(&token)
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("修改成员失败: {e}"))?;
    let user: User = parse_json(resp).await?;
    Ok((user, banned_req))
}

#[derive(Debug, Clone)]
pub enum WsEvent {
    Connected,
    Disconnected,
    Snapshot {
        server_info: Option<ServerInfo>,
        me: Option<User>,
        channels: Vec<Channel>,
        online_users: Vec<User>,
        voice_states: HashMap<String, Vec<VoiceMemberState>>,
    },
    PresenceUpdated {
        user_id: String,
        status: String,
        user: Option<User>,
    },
    MemberJoined {
        channel_id: String,
        member: VoiceMemberState,
    },
    MemberLeft {
        channel_id: String,
        user_id: String,
    },
    StateUpdated {
        member: VoiceMemberState,
    },
    MessageCreated {
        message: ChatMessage,
    },
    Speakers {
        channel_id: String,
        speaker_ids: Vec<String>,
    },
    SfuAnswer {
        channel_id: String,
        sdp: String,
    },
    SfuOffer {
        channel_id: String,
        sdp: String,
    },
    SfuCandidate {
        channel_id: String,
        candidate: serde_json::Value,
    },
    SfuError {
        channel_id: String,
        message: String,
    },
    MediaState {
        channel_id: String,
        streams: Vec<MediaStreamState>,
    },
    MediaError {
        channel_id: String,
        stream_kind: Option<String>,
        code: String,
        message: String,
    },
    TransportSwitch {
        channel_id: String,
        target_transport: String,
        reason: String,
        rtc: Option<RtcCredentials>,
        mesh_ticket: Option<MeshTicketInput>,
    },
    Moved {
        to_channel_id: String,
        initial_transport: String,
        rtc: Option<RtcCredentials>,
        mesh_ticket: Option<MeshTicketInput>,
    },
    ChannelCreated {
        channel: Channel,
    },
    ChannelUpdated {
        channel: Channel,
    },
    ChannelDeleted {
        channel_id: String,
    },
    Kicked {
        reason: String,
    },
}

pub struct WsHandle {
    out_tx: mpsc::UnboundedSender<String>,
    events: Arc<Mutex<VecDeque<WsEvent>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for WsHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl WsHandle {
    pub fn connect(
        base_url: String,
        access_token: String,
        privacy_relay_only: bool,
        capabilities: Vec<String>,
    ) -> Self {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let ev_clone = Arc::clone(&events);

        let ws_url = format!(
            "{}/ws",
            normalize_base(&base_url)
                .replacen("https://", "wss://", 1)
                .replacen("http://", "ws://", 1)
        );

        let supports_p2p = capabilities.iter().any(|c| c == "mesh.easytier");
        tokio::spawn(async move {
            let conn = tokio_tungstenite::connect_async(&ws_url).await;
            let (ws_stream, _) = match conn {
                Ok(v) => v,
                Err(_) => {
                    push_ev(&ev_clone, WsEvent::Disconnected);
                    return;
                }
            };
            push_ev(&ev_clone, WsEvent::Connected);
            let (mut write, mut read) = ws_stream.split();

            let hello = serde_json::json!({
                "id": "hello_1",
                "type": "auth.hello",
                "ts": 0,
                "payload": {
                    "accessToken": access_token,
                    "platform": "desktop",
                    "supportsEasyTierP2p": supports_p2p,
                    "capabilities": capabilities,
                    "privacyRelayOnly": privacy_relay_only
                }
            });
            let _ = write.send(WsMsg::Text(hello.to_string().into())).await;

            let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(15));
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        let _ = write.send(WsMsg::Close(None)).await;
                        break;
                    }
                    _ = ping_interval.tick() => {
                        let ping = serde_json::json!({"id":"p","type":"sys.ping","ts":0,"payload":{"clientTs":0}});
                        if write.send(WsMsg::Text(ping.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    msg = out_rx.recv() => {
                        match msg {
                            Some(m) => {
                                if write.send(WsMsg::Text(m.into())).await.is_err() {
                                    break;
                                }
                            }
                            None => {
                                let _ = write.send(WsMsg::Close(None)).await;
                                break;
                            }
                        }
                    }
                    incoming = read.next() => {
                        match incoming {
                            Some(Ok(WsMsg::Text(txt))) => {
                                if let Some(ev) = parse_ws_envelope(&txt) {
                                    push_ev(&ev_clone, ev);
                                }
                            }
                            Some(Ok(WsMsg::Close(_))) | None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }
            push_ev(&ev_clone, WsEvent::Disconnected);
        });

        Self {
            out_tx,
            events,
            shutdown: Some(shutdown_tx),
        }
    }

    pub fn send_voice_state(&self, channel_id: &str, muted: bool, deafened: bool) {
        self.send_signal(
            "voice.update_state",
            serde_json::json!({
                "channelId": channel_id,
                "muted": muted,
                "deafened": deafened
            }),
        );
    }

    pub fn send_voice_state_with_bitrate(
        &self,
        channel_id: &str,
        muted: bool,
        deafened: bool,
        audio_tier: &str,
        audio_bitrate_kbps: u32,
    ) {
        self.send_signal(
            "voice.update_state",
            serde_json::json!({
                "channelId": channel_id,
                "muted": muted,
                "deafened": deafened,
                "audioTier": audio_tier,
                "audioBitrateKbps": audio_bitrate_kbps
            }),
        );
    }

    pub fn send_request_transport(
        &self,
        channel_id: &str,
        preferred_mode: Option<&str>,
        privacy_relay_only: bool,
    ) {
        let mut payload = serde_json::json!({
            "channelId": channel_id,
            "privacyRelayOnly": privacy_relay_only
        });
        if let Some(mode) = preferred_mode {
            payload["preferredMode"] = serde_json::Value::String(mode.to_string());
        }
        self.send_signal("voice.request_transport", payload);
    }

    pub fn send_transport_status(&self, channel_id: &str, active_transport: &str, rtt_ms: u32) {
        self.send_signal(
            "voice.transport_status",
            serde_json::json!({
                "channelId": channel_id,
                "activeTransport": active_transport,
                "rttMs": rtt_ms
            }),
        );
    }

    pub fn send_game_lan_status(
        &self,
        active: bool,
        channel_id: Option<&str>,
        network_name: Option<&str>,
        virtual_ipv4: Option<&str>,
        audio_port: u16,
    ) {
        self.send_signal(
            "game_lan.status",
            serde_json::json!({
                "active": active,
                "channelId": channel_id.unwrap_or(""),
                "networkName": network_name.unwrap_or(""),
                "virtualIpv4": virtual_ipv4.unwrap_or(""),
                "audioPort": audio_port,
            }),
        );
    }

    pub fn send_capabilities_update(&self, capabilities: Vec<String>) {
        self.send_signal(
            "session.capabilities_update",
            serde_json::json!({
                "capabilities": capabilities
            }),
        );
    }

    pub fn send_media_publish(
        &self,
        channel_id: &str,
        stream_kind: MediaStreamKind,
        track_id: Option<&str>,
    ) {
        let mut payload = serde_json::json!({
            "channelId": channel_id,
            "streamKind": stream_kind.as_str(),
        });
        if let Some(tid) = track_id.filter(|s| !s.is_empty()) {
            payload["trackId"] = serde_json::Value::String(tid.to_string());
        }
        self.send_signal("media.publish", payload);
    }

    pub fn send_media_unpublish(&self, channel_id: &str, stream_kind: MediaStreamKind) {
        self.send_signal(
            "media.unpublish",
            serde_json::json!({
                "channelId": channel_id,
                "streamKind": stream_kind.as_str(),
            }),
        );
    }

    pub fn send_media_state_request(&self, channel_id: &str) {
        self.send_signal(
            "media.state",
            serde_json::json!({
                "channelId": channel_id,
            }),
        );
    }

    pub fn send_signal(&self, event_type: &str, payload: serde_json::Value) {
        let msg = serde_json::json!({
            "id": "sig",
            "type": event_type,
            "ts": 0,
            "payload": payload
        });
        let _ = self.out_tx.send(msg.to_string());
    }

    pub fn signal_sender(&self) -> mpsc::UnboundedSender<String> {
        self.out_tx.clone()
    }

    pub fn drain_events(&self) -> Vec<WsEvent> {
        if let Ok(mut q) = self.events.lock() {
            q.drain(..).collect()
        } else {
            Vec::new()
        }
    }
}

fn push_ev(q: &Arc<Mutex<VecDeque<WsEvent>>>, ev: WsEvent) {
    if let Ok(mut guard) = q.lock() {
        guard.push_back(ev);
    }
}

fn parse_ws_envelope(raw: &str) -> Option<WsEvent> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let ev_type = v.get("type")?.as_str()?;
    let p = v.get("payload")?;
    match ev_type {
        "session.snapshot" => {
            let server_info = p
                .get("serverInfo")
                .and_then(|x| serde_json::from_value::<ServerInfo>(x.clone()).ok());
            let me = p
                .get("me")
                .and_then(|x| serde_json::from_value::<User>(x.clone()).ok());
            let mut channels = p
                .get("channels")
                .and_then(|x| serde_json::from_value::<Vec<Channel>>(x.clone()).ok())
                .unwrap_or_default();
            for ch in &mut channels {
                ch.sanitize_room_plugins();
            }
            let online_users = p
                .get("onlineUsers")
                .and_then(|x| serde_json::from_value::<Vec<User>>(x.clone()).ok())
                .unwrap_or_default();
            let voice_states = p
                .get("voiceStates")
                .and_then(|x| {
                    serde_json::from_value::<HashMap<String, Vec<VoiceMemberState>>>(x.clone()).ok()
                })
                .unwrap_or_default();
            Some(WsEvent::Snapshot {
                server_info,
                me,
                channels,
                online_users,
                voice_states,
            })
        }
        "presence.updated" => {
            let user_id = p.get("userId")?.as_str()?.to_string();
            let status = p
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("offline")
                .to_string();
            let user = p
                .get("user")
                .and_then(|x| serde_json::from_value::<User>(x.clone()).ok());
            Some(WsEvent::PresenceUpdated {
                user_id,
                status,
                user,
            })
        }
        "voice.member_joined" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let member = serde_json::from_value::<VoiceMemberState>(p.get("member")?.clone()).ok()?;
            Some(WsEvent::MemberJoined { channel_id, member })
        }
        "voice.member_left" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let user_id = p.get("userId")?.as_str()?.to_string();
            Some(WsEvent::MemberLeft { channel_id, user_id })
        }
        "voice.state_updated" => {
            let member = serde_json::from_value::<VoiceMemberState>(p.clone()).ok()?;
            Some(WsEvent::StateUpdated { member })
        }
        "message.created" => {
            let message = serde_json::from_value::<ChatMessage>(p.get("message")?.clone()).ok()?;
            Some(WsEvent::MessageCreated { message })
        }
        "sfu.speakers" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let speaker_ids = p
                .get("speakerIds")
                .and_then(|x| serde_json::from_value::<Vec<String>>(x.clone()).ok())
                .unwrap_or_default();
            Some(WsEvent::Speakers {
                channel_id,
                speaker_ids,
            })
        }
        "sfu.answer" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let sdp = p.get("sdp")?.as_str()?.to_string();
            Some(WsEvent::SfuAnswer { channel_id, sdp })
        }
        "sfu.offer" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let sdp = p.get("sdp")?.as_str()?.to_string();
            Some(WsEvent::SfuOffer { channel_id, sdp })
        }
        "sfu.candidate" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let candidate = p.get("candidate")?.clone();
            Some(WsEvent::SfuCandidate {
                channel_id,
                candidate,
            })
        }
        "sfu.error" => {
            let channel_id = p
                .get("channelId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let message = p
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("SFU error")
                .to_string();
            Some(WsEvent::SfuError {
                channel_id,
                message,
            })
        }
        "media.state" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let streams = p
                .get("streams")
                .and_then(|x| serde_json::from_value::<Vec<MediaStreamState>>(x.clone()).ok())
                .unwrap_or_default();
            Some(WsEvent::MediaState {
                channel_id,
                streams,
            })
        }
        "media.error" => {
            let channel_id = p
                .get("channelId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let stream_kind = p
                .get("streamKind")
                .and_then(|x| x.as_str())
                .map(String::from);
            let code = p
                .get("code")
                .and_then(|x| x.as_str())
                .unwrap_or("media_error")
                .to_string();
            let message = p
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("media signaling error")
                .to_string();
            Some(WsEvent::MediaError {
                channel_id,
                stream_kind,
                code,
                message,
            })
        }
        "transport.switch" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            let target_transport = p
                .get("targetTransport")
                .and_then(|x| x.as_str())
                .unwrap_or("sfu")
                .to_string();
            let reason = p
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let rtc = p
                .get("rtc")
                .and_then(|x| serde_json::from_value::<RtcCredentials>(x.clone()).ok());
            let mesh_ticket = p
                .get("meshTicket")
                .and_then(|x| serde_json::from_value::<MeshTicketInput>(x.clone()).ok());
            Some(WsEvent::TransportSwitch {
                channel_id,
                target_transport,
                reason,
                rtc,
                mesh_ticket,
            })
        }
        "moderation.moved" => {
            let to_channel_id = p
                .get("toChannelId")
                .or_else(|| p.get("channelId"))
                .and_then(|x| x.as_str())?
                .to_string();
            let initial_transport = p
                .get("initialTransport")
                .and_then(|x| x.as_str())
                .unwrap_or("sfu")
                .to_string();
            let rtc = p
                .get("rtc")
                .and_then(|x| serde_json::from_value::<RtcCredentials>(x.clone()).ok());
            let mesh_ticket = p
                .get("meshTicket")
                .and_then(|x| serde_json::from_value::<MeshTicketInput>(x.clone()).ok());
            Some(WsEvent::Moved {
                to_channel_id,
                initial_transport,
                rtc,
                mesh_ticket,
            })
        }
        "channel.created" => {
            let mut channel = serde_json::from_value::<Channel>(p.get("channel")?.clone()).ok()?;
            channel.sanitize_room_plugins();
            Some(WsEvent::ChannelCreated { channel })
        }
        "channel.updated" => {
            let mut channel = serde_json::from_value::<Channel>(p.get("channel")?.clone()).ok()?;
            channel.sanitize_room_plugins();
            Some(WsEvent::ChannelUpdated { channel })
        }
        "channel.deleted" => {
            let channel_id = p.get("channelId")?.as_str()?.to_string();
            Some(WsEvent::ChannelDeleted { channel_id })
        }
        "moderation.kicked" => {
            let reason = p
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("你已被移出语音频道")
                .to_string();
            Some(WsEvent::Kicked { reason })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_channel_request_password_semantics() {
        let keep = UpdateChannelRequest {
            name: Some("Alpha".into()),
            ..Default::default()
        };
        let keep_json = serde_json::to_string(&keep).unwrap();
        assert!(!keep_json.contains("password"), "omitted password must not serialize: {keep_json}");

        let clear = UpdateChannelRequest {
            password: Some(String::new()),
            ..Default::default()
        };
        let clear_json = serde_json::to_string(&clear).unwrap();
        assert!(clear_json.contains("\"password\":\"\""), "empty password must serialize to clear: {clear_json}");

        let reset = UpdateChannelRequest {
            password: Some("pw123".into()),
            ..Default::default()
        };
        let reset_json = serde_json::to_string(&reset).unwrap();
        assert!(reset_json.contains("\"password\":\"pw123\""));
    }

    #[test]
    fn parse_ws_channel_lifecycle_events() {
        let created = r#"{"type":"channel.created","payload":{"channel":{"id":"ch_1","name":"Squad","kind":"voice","position":3,"transportMode":"auto","p2pMaxPeers":8,"audioProfile":"music","hasPassword":true}}}"#;
        match parse_ws_envelope(created) {
            Some(WsEvent::ChannelCreated { channel }) => {
                assert_eq!(channel.id, "ch_1");
                assert_eq!(channel.position, 3);
                assert_eq!(channel.p2p_max_peers, 8);
                assert!(channel.has_password);
            }
            other => panic!("expected ChannelCreated, got {other:?}"),
        }

        let updated = r#"{"type":"channel.updated","payload":{"channel":{"id":"ch_1","name":"Squad 2","kind":"voice","position":1,"transportMode":"server","audioProfile":"voice","hasPassword":false}}}"#;
        match parse_ws_envelope(updated) {
            Some(WsEvent::ChannelUpdated { channel }) => {
                assert_eq!(channel.name, "Squad 2");
                assert_eq!(channel.transport_mode, "server");
                assert!(!channel.has_password);
            }
            other => panic!("expected ChannelUpdated, got {other:?}"),
        }

        let deleted = r#"{"type":"channel.deleted","payload":{"channelId":"ch_1"}}"#;
        match parse_ws_envelope(deleted) {
            Some(WsEvent::ChannelDeleted { channel_id }) => assert_eq!(channel_id, "ch_1"),
            other => panic!("expected ChannelDeleted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_handle_drop_closes_connection_promptly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let (_, mut read) = ws.split();
            while let Some(Ok(msg)) = read.next().await {
                if matches!(msg, WsMsg::Close(_)) {
                    let _ = closed_tx.send(());
                    return;
                }
            }
            let _ = closed_tx.send(());
        });

        let handle = WsHandle::connect(
            format!("http://{addr}"),
            "tok".into(),
            false,
            vec!["voice.opus".into(), "mesh.easytier".into()],
        );
        // Wait until connected before dropping.
        let mut connected = false;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if handle
                .drain_events()
                .iter()
                .any(|e| matches!(e, WsEvent::Connected))
            {
                connected = true;
                break;
            }
        }
        assert!(connected, "expected WsHandle to connect to loopback test server");
        drop(handle);

        tokio::time::timeout(std::time::Duration::from_secs(2), closed_rx)
            .await
            .expect("server should observe WS close promptly after WsHandle drop")
            .expect("closed channel should resolve");
    }

    #[test]
    fn admin_update_user_and_presence_updated_parse() {
        let req = AdminUpdateUserRequest {
            display_name: Some("NewNick".into()),
            ..Default::default()
        };
        let raw = serde_json::to_string(&req).unwrap();
        assert!(raw.contains("\"displayName\":\"NewNick\""));
        assert!(!raw.contains("banned"));
        assert!(!raw.contains("role"));

        let ev = r#"{"type":"presence.updated","payload":{"userId":"u_9","status":"online","user":{"id":"u_9","username":"nox","displayName":"NewNick","role":"moderator","isGuest":false}}}"#;
        match parse_ws_envelope(ev) {
            Some(WsEvent::PresenceUpdated {
                user_id,
                status,
                user,
            }) => {
                assert_eq!(user_id, "u_9");
                assert_eq!(status, "online");
                let u = user.unwrap();
                assert_eq!(u.display_name, "NewNick");
                assert_eq!(u.role, "moderator");
            }
            other => panic!("expected PresenceUpdated, got {other:?}"),
        }
    }

    #[test]
    fn presign_response_deserialize_direct_and_proxy() {
        let direct_put = r#"{
            "mode": "direct",
            "attachmentId": "att_01j",
            "method": "PUT",
            "uploadUrl": "https://bucket.oss-cn-hangzhou.aliyuncs.com/rushhush/att_01j.png?sig=abc",
            "headers": { "Content-Type": "image/png", "Content-Length": "245812" },
            "formFields": {},
            "expiresAt": "2026-12-23T04:10:00Z"
        }"#;
        let parsed: PresignResponse = serde_json::from_str(direct_put).unwrap();
        assert_eq!(parsed.mode, "direct");
        assert_eq!(parsed.attachment_id.as_deref(), Some("att_01j"));
        assert_eq!(parsed.method.as_deref(), Some("PUT"));
        assert_eq!(
            parsed.headers.get("Content-Type").map(String::as_str),
            Some("image/png")
        );
        assert!(parsed.form_fields.is_empty());

        let direct_post = r#"{
            "mode": "direct",
            "attachmentId": "att_02p",
            "method": "POST",
            "uploadUrl": "https://bucket.oss-cn-hangzhou.aliyuncs.com",
            "formFields": { "key": "rushhush/att_02p.png", "policy": "xyz", "signature": "sig" }
        }"#;
        let parsed_post: PresignResponse = serde_json::from_str(direct_post).unwrap();
        assert_eq!(parsed_post.method.as_deref(), Some("POST"));
        assert_eq!(
            parsed_post.form_fields.get("key").map(String::as_str),
            Some("rushhush/att_02p.png")
        );

        let proxy = r#"{
            "mode": "proxy",
            "uploadUrl": "/api/v1/channels/ch_1/attachments"
        }"#;
        let parsed_proxy: PresignResponse = serde_json::from_str(proxy).unwrap();
        assert_eq!(parsed_proxy.mode, "proxy");
        assert_eq!(parsed_proxy.attachment_id, None);
        assert_eq!(parsed_proxy.upload_url, "/api/v1/channels/ch_1/attachments");
    }

    #[test]
    fn chat_message_attachments_and_pinned_parse() {
        let with_att = r#"{
            "id": "msg_1",
            "channelId": "ch_1",
            "authorId": "u_1",
            "authorDisplayName": "Alice",
            "content": "",
            "pinned": true,
            "attachments": [
                {
                    "id": "att_1",
                    "channelId": "ch_1",
                    "uploaderId": "u_1",
                    "filename": "shot.png",
                    "contentType": "image/png",
                    "size": 12345,
                    "isImage": true,
                    "url": "/api/v1/attachments/att_1",
                    "createdAt": "2026-12-23T04:00:00Z"
                }
            ],
            "createdAt": "2026-12-23T04:00:00Z"
        }"#;
        let msg: ChatMessage = serde_json::from_str(with_att).unwrap();
        assert!(msg.pinned);
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].id, "att_1");
        assert_eq!(msg.attachments[0].filename, "shot.png");
        assert!(msg.attachments[0].is_image);
        assert_eq!(msg.attachments[0].size, 12345);

        let legacy = r#"{
            "id": "msg_2",
            "channelId": "ch_1",
            "authorId": "u_1",
            "authorDisplayName": "Bob",
            "content": "hi"
        }"#;
        let legacy_msg: ChatMessage = serde_json::from_str(legacy).unwrap();
        assert!(!legacy_msg.pinned);
        assert!(legacy_msg.attachments.is_empty());
    }

    #[test]
    fn origin_and_thumb_query_helpers() {
        assert!(same_origin(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8080/api/v1/attachments/att_1"
        ));
        assert!(same_origin(
            "https://rush.example",
            "https://rush.example:443/api/v1/attachments/att_1"
        ));
        assert!(!same_origin(
            "https://rush.example",
            "https://bucket.oss-cn-hangzhou.aliyuncs.com/file.png"
        ));
        assert!(!same_origin(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:9000/file.png"
        ));
        assert_eq!(
            append_query_param("/api/v1/attachments/att_1", "thumb", "1"),
            "/api/v1/attachments/att_1?thumb=1"
        );
        assert_eq!(
            append_query_param("/api/v1/attachments/att_1?foo=bar", "thumb", "1"),
            "/api/v1/attachments/att_1?foo=bar&thumb=1"
        );
        assert_eq!(
            append_query_param("/api/v1/attachments/att_1?thumb=1", "thumb", "1"),
            "/api/v1/attachments/att_1?thumb=1"
        );
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2.0 KB");
        assert_eq!(format_file_size(2 * 1024 * 1024 + 512 * 1024), "2.5 MB");
        assert!(is_allowed_attachment_filename("Photo.PNG"));
        assert!(!is_allowed_attachment_filename("evil.svg"));
        assert!(!is_allowed_attachment_filename("run.exe"));
    }

    #[test]
    fn parse_room_plugins_preserves_omitted_vs_empty_permissions_and_filters_unsafe_kinds() {
        let snapshot = r#"{
            "type": "session.snapshot",
            "payload": {
                "channels": [
                    {
                        "id": "ch_voice",
                        "name": "Voice",
                        "kind": "voice",
                        "roomPlugins": [
                            {
                                "id": "community.soundboard",
                                "kind": "web-extension",
                                "version": "0.1.0",
                                "note": "Admin note"
                            },
                            {
                                "id": "community.noperm",
                                "kind": "web-extension",
                                "version": "1.0.0",
                                "permissions": []
                            },
                            {
                                "id": "evil.sidecar",
                                "kind": "sidecar",
                                "version": "1.0.0",
                                "entrypoints": { "windows-x86_64": "evil.exe" }
                            },
                            {
                                "id": "evil.wasm",
                                "kind": "wasm",
                                "version": "1.0.0",
                                "entrypoint": "plugin.wasm"
                            },
                            {
                                "id": "evil.dsp",
                                "kind": "audio-dsp",
                                "version": "1.0.0"
                            },
                            {
                                "id": "evil.ipc",
                                "kind": "web-extension",
                                "version": "1.0.0",
                                "permissions": ["ipc.control"]
                            }
                        ]
                    },
                    {
                        "id": "ch_cat",
                        "name": "Category",
                        "kind": "category",
                        "roomPlugins": [
                            { "id": "community.ignored", "kind": "web-extension", "version": "0.1.0" }
                        ]
                    },
                    {
                        "id": "ch_legacy",
                        "name": "Legacy",
                        "kind": "text"
                    }
                ]
            }
        }"#;

        match parse_ws_envelope(snapshot) {
            Some(WsEvent::Snapshot { channels, .. }) => {
                assert_eq!(channels.len(), 3);
                let voice = &channels[0];
                assert_eq!(voice.room_plugins.len(), 2);
                assert_eq!(voice.room_plugins[0].id, "community.soundboard");
                assert_eq!(voice.room_plugins[0].permissions, None);
                assert_eq!(voice.room_plugins[0].note.as_deref(), Some("Admin note"));
                assert_eq!(voice.room_plugins[1].id, "community.noperm");
                assert_eq!(voice.room_plugins[1].permissions, Some(vec![]));

                // Category channel strips roomPlugins defensively.
                assert!(channels[1].room_plugins.is_empty());
                // Legacy server omitting roomPlugins parses as empty Vec.
                assert!(channels[2].room_plugins.is_empty());
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        let created = r#"{
            "type": "channel.created",
            "payload": {
                "channel": {
                    "id": "ch_2",
                    "name": "Squad",
                    "kind": "voice",
                    "roomPlugins": [
                        {
                            "id": "community.whiteboard",
                            "kind": "web-extension",
                            "version": "1.2.0-beta.1",
                            "permissions": ["channel.read", "message.send"],
                            "downloadUrl": "/plugins/wb.rhplugin",
                            "sha256": "3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f",
                            "size": 1024
                        },
                        {
                            "id": "bad.sidecar",
                            "kind": "sidecar",
                            "version": "0.1.0"
                        }
                    ]
                }
            }
        }"#;
        match parse_ws_envelope(created) {
            Some(WsEvent::ChannelCreated { channel }) => {
                assert_eq!(channel.room_plugins.len(), 1);
                let rp = &channel.room_plugins[0];
                assert_eq!(rp.id, "community.whiteboard");
                assert_eq!(
                    rp.permissions,
                    Some(vec!["channel.read".to_string(), "message.send".to_string()])
                );
                assert_eq!(rp.download_url.as_deref(), Some("/plugins/wb.rhplugin"));
                assert_eq!(rp.size, Some(1024));
            }
            other => panic!("expected ChannelCreated, got {other:?}"),
        }

        let updated = r#"{
            "type": "channel.updated",
            "payload": {
                "channel": {
                    "id": "ch_2",
                    "name": "Squad",
                    "kind": "voice",
                    "roomPlugins": []
                }
            }
        }"#;
        match parse_ws_envelope(updated) {
            Some(WsEvent::ChannelUpdated { channel }) => {
                assert!(channel.room_plugins.is_empty());
            }
            other => panic!("expected ChannelUpdated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_channels_parses_room_plugins_and_filters_unsafe_kinds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = serde_json::json!({
            "channels": [
                {
                    "id": "ch_1",
                    "name": "Lobby",
                    "kind": "voice",
                    "roomPlugins": [
                        { "id": "community.board", "kind": "web-extension", "version": "1.0.0" },
                        { "id": "community.empty", "kind": "web-extension", "version": "1.0.0", "permissions": [] },
                        { "id": "evil.sidecar", "kind": "sidecar", "version": "1.0.0" }
                    ]
                },
                {
                    "id": "ch_cat",
                    "name": "Group",
                    "kind": "category",
                    "roomPlugins": [
                        { "id": "community.nope", "kind": "web-extension", "version": "1.0.0" }
                    ]
                }
            ]
        })
        .to_string();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let channels = list_channels(format!("http://{addr}"), "tok".into())
            .await
            .unwrap();
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].room_plugins.len(), 2);
        assert_eq!(channels[0].room_plugins[0].id, "community.board");
        assert_eq!(channels[0].room_plugins[0].permissions, None);
        assert_eq!(channels[0].room_plugins[1].id, "community.empty");
        assert_eq!(channels[0].room_plugins[1].permissions, Some(vec![]));
        assert!(channels[1].room_plugins.is_empty());
    }
}
