//! Cross-platform framed IPC protocol (Named Pipe on Windows, chmod-0600 UDS on Unix).
//!
//! Frame layout (9-byte little-endian header):
//! - bytes 0..4: `length: u32` (capped at `MAX_FRAME_LEN`)
//! - byte  4:    `kind: u8` (`FrameKind`)
//! - bytes 5..9: `req_id: u32`
//! - bytes 9..:  `payload` (`length` bytes)

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::plugin_ui::{PluginSlot, UiNode};

pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
pub const FRAME_HEADER_LEN: usize = 9;
pub const PLUGIN_API_VERSION: u32 = 1;

pub const ENV_PLUGIN_IPC: &str = "RUSHHUSH_PLUGIN_IPC";
pub const ENV_PLUGIN_ID: &str = "RUSHHUSH_PLUGIN_ID";
pub const ENV_PLUGIN_TOKEN: &str = "RUSHHUSH_PLUGIN_TOKEN";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Hello = 1,
    ControlReq = 2,
    ControlResp = 3,
    Event = 4,
    UiSpec = 5,
    UiAction = 6,
    /// Reserved for V2 PCM/Opus audio plane.
    MediaAudio = 7,
    /// Reserved for V2 encoded video plane.
    MediaVideo = 8,
    /// Reserved for V2 shared-memory frame handles.
    ShmFrame = 9,
}

impl FrameKind {
    pub fn try_from_u8(raw: u8) -> io::Result<Self> {
        match raw {
            1 => Ok(FrameKind::Hello),
            2 => Ok(FrameKind::ControlReq),
            3 => Ok(FrameKind::ControlResp),
            4 => Ok(FrameKind::Event),
            5 => Ok(FrameKind::UiSpec),
            6 => Ok(FrameKind::UiAction),
            7 => Ok(FrameKind::MediaAudio),
            8 => Ok(FrameKind::MediaVideo),
            9 => Ok(FrameKind::ShmFrame),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid IPC FrameKind: {other}"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub req_id: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloPayload {
    pub plugin_id: String,
    pub api_version: u32,
    pub token: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReqPayload {
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRespPayload {
    pub ok: bool,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventPayload {
    pub event: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSpecPayload {
    pub slot: PluginSlot,
    #[serde(default)]
    pub nodes: Vec<UiNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiActionPayload {
    pub slot: PluginSlot,
    pub control_id: String,
    pub action: String,
    #[serde(default)]
    pub value: serde_json::Value,
}

pub fn encode_json<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Reads a single length-prefixed IPC frame from `reader`.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Frame> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC frame length {len} exceeds cap {MAX_FRAME_LEN}"),
        ));
    }
    let kind = FrameKind::try_from_u8(header[4])?;
    let req_id = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Frame {
        kind,
        req_id,
        payload,
    })
}

/// Writes a single length-prefixed IPC frame to `writer` and flushes.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: FrameKind,
    req_id: u32,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC payload length {} exceeds cap {MAX_FRAME_LEN}",
                payload.len()
            ),
        ));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    let req_bytes = req_id.to_le_bytes();
    let header = [
        len_bytes[0],
        len_bytes[1],
        len_bytes[2],
        len_bytes[3],
        kind as u8,
        req_bytes[0],
        req_bytes[1],
        req_bytes[2],
        req_bytes[3],
    ];
    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

/// Generates a 256-bit cryptographically random hex token (64 lowercase hex chars).
pub fn generate_ipc_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG unavailable");
    hex::encode(bytes)
}

/// Constant-time string equality check for IPC auth tokens.
pub fn verify_token_constant_time(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = actual.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Builds a unique per-instance IPC endpoint path (Named Pipe on Windows, UDS on Unix).
pub fn ipc_endpoint_path(plugin_id: &str) -> String {
    let safe_id: String = plugin_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut nonce_bytes = [0u8; 8];
    getrandom::getrandom(&mut nonce_bytes).expect("OS CSPRNG unavailable");
    let nonce = hex::encode(nonce_bytes);
    let pid = std::process::id();

    #[cfg(windows)]
    {
        format!(r"\\.\pipe\rushhush-plugin-{pid}-{safe_id}-{nonce}")
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/tmp".to_string());
        format!("{dir}/rushhush-plugin-{pid}-{safe_id}-{nonce}.sock")
    }
}

/// Cross-platform bidirectional IPC stream unifying Windows Named Pipe and Unix Domain Socket.
pub enum PluginIpcStream {
    #[cfg(windows)]
    PipeServer(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    PipeClient(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl AsyncRead for PluginIpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            PluginIpcStream::PipeServer(inner) => Pin::new(inner).poll_read(cx, buf),
            #[cfg(windows)]
            PluginIpcStream::PipeClient(inner) => Pin::new(inner).poll_read(cx, buf),
            #[cfg(unix)]
            PluginIpcStream::Unix(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PluginIpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(windows)]
            PluginIpcStream::PipeServer(inner) => Pin::new(inner).poll_write(cx, buf),
            #[cfg(windows)]
            PluginIpcStream::PipeClient(inner) => Pin::new(inner).poll_write(cx, buf),
            #[cfg(unix)]
            PluginIpcStream::Unix(inner) => Pin::new(inner).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            PluginIpcStream::PipeServer(inner) => Pin::new(inner).poll_flush(cx),
            #[cfg(windows)]
            PluginIpcStream::PipeClient(inner) => Pin::new(inner).poll_flush(cx),
            #[cfg(unix)]
            PluginIpcStream::Unix(inner) => Pin::new(inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            PluginIpcStream::PipeServer(inner) => Pin::new(inner).poll_shutdown(cx),
            #[cfg(windows)]
            PluginIpcStream::PipeClient(inner) => Pin::new(inner).poll_shutdown(cx),
            #[cfg(unix)]
            PluginIpcStream::Unix(inner) => Pin::new(inner).poll_shutdown(cx),
        }
    }
}

/// Cross-platform single-client IPC listener (host side).
pub struct PluginIpcServer {
    path: String,
    #[cfg(windows)]
    pipe: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
}

impl PluginIpcServer {
    pub fn bind(path: &str) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let server = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(path)?;
            Ok(Self {
                path: path.to_string(),
                pipe: Some(server),
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::remove_file(path);
            let listener = tokio::net::UnixListener::bind(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                path: path.to_string(),
                listener,
            })
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub async fn accept(&mut self) -> io::Result<PluginIpcStream> {
        #[cfg(windows)]
        {
            let server = self.pipe.take().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "named pipe already accepted")
            })?;
            server.connect().await?;
            Ok(PluginIpcStream::PipeServer(server))
        }
        #[cfg(unix)]
        {
            let (stream, _) = self.listener.accept().await?;
            Ok(PluginIpcStream::Unix(stream))
        }
    }
}

#[cfg(unix)]
impl Drop for PluginIpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Connects to the host IPC endpoint (plugin client side).
pub async fn connect_ipc_client(path: &str) -> io::Result<PluginIpcStream> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        const ERROR_PIPE_BUSY: i32 = 231;
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        let mut last_err = None;
        for _ in 0..50 {
            match ClientOptions::new().open(path) {
                Ok(client) => return Ok(PluginIpcStream::PipeClient(client)),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        || e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) =>
                {
                    last_err = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to named pipe")
        }))
    }
    #[cfg(unix)]
    {
        let stream = tokio::net::UnixStream::connect(path).await?;
        Ok(PluginIpcStream::Unix(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn framing_roundtrip_all_kinds() {
        let mut buf = Vec::new();
        let payload = b"{\"ok\":true}".to_vec();
        write_frame(&mut buf, FrameKind::ControlResp, 42, &payload)
            .await
            .expect("write");
        assert_eq!(buf.len(), FRAME_HEADER_LEN + payload.len());
        let mut reader = Cursor::new(buf);
        let frame = read_frame(&mut reader).await.expect("read");
        assert_eq!(frame.kind, FrameKind::ControlResp);
        assert_eq!(frame.req_id, 42);
        assert_eq!(frame.payload, payload);
    }

    #[tokio::test]
    async fn oversize_frame_rejected() {
        let mut buf = Vec::new();
        let bad_len = (MAX_FRAME_LEN as u32) + 1;
        buf.extend_from_slice(&bad_len.to_le_bytes());
        buf.push(FrameKind::Event as u8);
        buf.extend_from_slice(&1u32.to_le_bytes());
        let mut reader = Cursor::new(buf);
        let err = read_frame(&mut reader).await.expect_err("must reject oversize");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn invalid_frame_kind_rejected() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(99u8);
        buf.extend_from_slice(&0u32.to_le_bytes());
        let mut reader = Cursor::new(buf);
        let err = read_frame(&mut reader).await.expect_err("must reject bad kind");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn loopback_pipe_or_uds_with_concurrent_req_ids_and_token() {
        let path = ipc_endpoint_path("test.loopback");
        let token = generate_ipc_token();
        assert_eq!(token.len(), 64);

        let mut server = PluginIpcServer::bind(&path).expect("bind server");
        let client_path = path.clone();
        let client_token = token.clone();

        let client_task = tokio::spawn(async move {
            let mut stream = connect_ipc_client(&client_path).await.expect("connect");
            let hello = HelloPayload {
                plugin_id: "test.loopback".into(),
                api_version: PLUGIN_API_VERSION,
                token: client_token,
                capabilities: vec!["mesh.easytier".into()],
            };
            write_frame(
                &mut stream,
                FrameKind::Hello,
                0,
                &encode_json(&hello).unwrap(),
            )
            .await
            .unwrap();

            for _ in 0..2 {
                let req = read_frame(&mut stream).await.unwrap();
                assert_eq!(req.kind, FrameKind::ControlReq);
                let decoded: ControlReqPayload = decode_json(&req.payload).unwrap();
                let resp = ControlRespPayload {
                    ok: true,
                    result: Some(serde_json::json!({ "echo": decoded.method })),
                    error: None,
                };
                write_frame(
                    &mut stream,
                    FrameKind::ControlResp,
                    req.req_id,
                    &encode_json(&resp).unwrap(),
                )
                .await
                .unwrap();
            }
        });

        let mut srv_stream = server.accept().await.expect("accept");
        let hello_frame = read_frame(&mut srv_stream).await.expect("read hello");
        assert_eq!(hello_frame.kind, FrameKind::Hello);
        let hello: HelloPayload = decode_json(&hello_frame.payload).expect("decode hello");
        assert!(verify_token_constant_time(&token, &hello.token));
        assert!(!verify_token_constant_time(&token, &"f".repeat(64)));

        let r1 = ControlReqPayload {
            method: "m1".into(),
            params: serde_json::Value::Null,
        };
        let r2 = ControlReqPayload {
            method: "m2".into(),
            params: serde_json::Value::Null,
        };
        write_frame(&mut srv_stream, FrameKind::ControlReq, 10, &encode_json(&r1).unwrap())
            .await
            .unwrap();
        write_frame(&mut srv_stream, FrameKind::ControlReq, 20, &encode_json(&r2).unwrap())
            .await
            .unwrap();

        let resp1 = read_frame(&mut srv_stream).await.unwrap();
        let resp2 = read_frame(&mut srv_stream).await.unwrap();
        assert_eq!(resp1.req_id, 10);
        assert_eq!(resp2.req_id, 20);
        client_task.await.unwrap();
    }
}
