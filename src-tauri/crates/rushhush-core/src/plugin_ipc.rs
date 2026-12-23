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
    /// V2 encoded audio plane (binary envelope: stream_id, timestamp_ms, flags, payload).
    MediaAudio = 7,
    /// V2 encoded video plane (binary envelope: stream_id, pts_ms, keyframe, codec, payload).
    MediaVideo = 8,
    /// V2 shared-memory RGBA/BGRA texture frame notification (JSON).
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

// ---------------------------------------------------------------------------
// V2 High-Throughput Media & Shared-Memory Frame Payloads (kind = 7 / 8 / 9)
// ---------------------------------------------------------------------------

/// Maximum UTF-8 byte length of a media `stream_id` in `MediaAudio` / `MediaVideo` frames.
pub const MAX_MEDIA_STREAM_ID_LEN: usize = 128;

/// Fixed binary header size for `MediaAudio` (`stream_id_len: u16 | flags: u16 | timestamp_ms: u64`).
pub const MEDIA_AUDIO_HEADER_LEN: usize = 12;
/// Audio frame indicates comfort noise / silence.
pub const MEDIA_AUDIO_FLAG_SILENCE: u16 = 0x0001;
/// Audio frame generated under DTX.
pub const MEDIA_AUDIO_FLAG_DTX: u16 = 0x0002;
/// Audio frame carries screen-share system/application audio (`screen_audio`).
pub const MEDIA_AUDIO_FLAG_SCREEN_AUDIO: u16 = 0x0004;

/// Fixed binary header size for `MediaVideo` (`stream_id_len: u16 | codec: u8 | flags: u8 | pts_ms: u64`).
pub const MEDIA_VIDEO_HEADER_LEN: usize = 12;
/// Bit 0 in `MediaVideo` flags marks a keyframe (IDR / VP8 keyframe).
pub const MEDIA_VIDEO_FLAG_KEYFRAME: u8 = 0x01;

/// Maximum permitted `ShmFrame` width (8K UHD).
pub const MAX_SHM_WIDTH: u32 = 7680;
/// Maximum permitted `ShmFrame` height (8K UHD).
pub const MAX_SHM_HEIGHT: u32 = 4320;
/// Maximum permitted single-slot pixel buffer size (64 MiB).
pub const MAX_SHM_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Maximum ring slot count accepted in `ShmFrame` notifications.
pub const MAX_SHM_SLOTS: u32 = 8;
/// Required prefix for OS shared-memory segment names.
pub const SHM_NAME_PREFIX: &str = "rushhush-shm-";
/// Maximum length of a sanitized SHM segment name.
pub const MAX_SHM_NAME_LEN: usize = 96;

/// Validates a media `stream_id` (non-empty, bounded length, printable ASCII without control chars).
pub fn validate_media_stream_id(stream_id: &str) -> io::Result<()> {
    if stream_id.is_empty() || stream_id.len() > MAX_MEDIA_STREAM_ID_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "media stream_id length {} outside 1..={MAX_MEDIA_STREAM_ID_LEN}",
                stream_id.len()
            ),
        ));
    }
    if !stream_id
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media stream_id contains forbidden characters",
        ));
    }
    Ok(())
}

/// Validates a `ShmFrame` shared-memory name against path traversal and OS namespace escapes.
///
/// Must start with `rushhush-shm-`, be `<= 96` ASCII chars from `[a-zA-Z0-9._-]`, and never
/// contain `..`.
pub fn sanitize_shm_name(name: &str) -> bool {
    if !name.starts_with(SHM_NAME_PREFIX)
        || name.len() <= SHM_NAME_PREFIX.len()
        || name.len() > MAX_SHM_NAME_LEN
    {
        return false;
    }
    if name.contains("..") {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Validates a `canvasId` (1..=64 ASCII chars in `[a-zA-Z0-9._-]`, no `..`, not `.`).
pub fn sanitize_canvas_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 || id == "." || id.contains("..") {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Binary payload for `FrameKind::MediaAudio (7)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAudioFrame {
    pub stream_id: String,
    pub timestamp_ms: u64,
    pub flags: u16,
    pub payload: Vec<u8>,
}

/// Encodes a `MediaAudioFrame` into its compact little-endian binary IPC payload.
pub fn encode_media_audio(frame: &MediaAudioFrame) -> io::Result<Vec<u8>> {
    validate_media_stream_id(&frame.stream_id)?;
    let id_bytes = frame.stream_id.as_bytes();
    let total = MEDIA_AUDIO_HEADER_LEN
        .checked_add(id_bytes.len())
        .and_then(|n| n.checked_add(frame.payload.len()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "MediaAudio size overflow"))?;
    if total > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MediaAudio frame size {total} exceeds cap {MAX_FRAME_LEN}"),
        ));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(id_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(&frame.flags.to_le_bytes());
    out.extend_from_slice(&frame.timestamp_ms.to_le_bytes());
    out.extend_from_slice(id_bytes);
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

/// Decodes a `MediaAudioFrame` from its binary IPC payload with strict bounds checks.
pub fn decode_media_audio(bytes: &[u8]) -> io::Result<MediaAudioFrame> {
    if bytes.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MediaAudio payload length {} exceeds cap {MAX_FRAME_LEN}", bytes.len()),
        ));
    }
    if bytes.len() < MEDIA_AUDIO_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MediaAudio payload shorter than 12-byte header",
        ));
    }
    let id_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let flags = u16::from_le_bytes([bytes[2], bytes[3]]);
    let timestamp_ms = u64::from_le_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let id_end = MEDIA_AUDIO_HEADER_LEN.checked_add(id_len).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "MediaAudio stream_id offset overflow")
    })?;
    if id_end > bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MediaAudio stream_id_len exceeds payload length",
        ));
    }
    let stream_id = std::str::from_utf8(&bytes[MEDIA_AUDIO_HEADER_LEN..id_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "MediaAudio stream_id not UTF-8"))?
        .to_string();
    validate_media_stream_id(&stream_id)?;
    let payload = bytes[id_end..].to_vec();
    Ok(MediaAudioFrame {
        stream_id,
        timestamp_ms,
        flags,
        payload,
    })
}

/// Video codec identifier carried in `FrameKind::MediaVideo (8)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum VideoCodecId {
    Vp8 = 1,
    H264 = 2,
    RawRgba = 3,
}

impl VideoCodecId {
    pub fn try_from_u8(raw: u8) -> io::Result<Self> {
        match raw {
            1 => Ok(Self::Vp8),
            2 => Ok(Self::H264),
            3 => Ok(Self::RawRgba),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid MediaVideo codec id: {other}"),
            )),
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Vp8 => "video/VP8",
            Self::H264 => "video/H264",
            Self::RawRgba => "video/x-raw-rgba",
        }
    }
}

/// Binary payload for `FrameKind::MediaVideo (8)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaVideoFrame {
    pub stream_id: String,
    pub pts_ms: u64,
    pub keyframe: bool,
    pub codec: VideoCodecId,
    pub payload: Vec<u8>,
}

/// Encodes a `MediaVideoFrame` into its compact little-endian binary IPC payload.
pub fn encode_media_video(frame: &MediaVideoFrame) -> io::Result<Vec<u8>> {
    validate_media_stream_id(&frame.stream_id)?;
    let id_bytes = frame.stream_id.as_bytes();
    let total = MEDIA_VIDEO_HEADER_LEN
        .checked_add(id_bytes.len())
        .and_then(|n| n.checked_add(frame.payload.len()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "MediaVideo size overflow"))?;
    if total > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MediaVideo frame size {total} exceeds cap {MAX_FRAME_LEN}"),
        ));
    }
    let flags = if frame.keyframe {
        MEDIA_VIDEO_FLAG_KEYFRAME
    } else {
        0
    };
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(id_bytes.len() as u16).to_le_bytes());
    out.push(frame.codec as u8);
    out.push(flags);
    out.extend_from_slice(&frame.pts_ms.to_le_bytes());
    out.extend_from_slice(id_bytes);
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

/// Decodes a `MediaVideoFrame` from its binary IPC payload with strict bounds checks.
pub fn decode_media_video(bytes: &[u8]) -> io::Result<MediaVideoFrame> {
    if bytes.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MediaVideo payload length {} exceeds cap {MAX_FRAME_LEN}", bytes.len()),
        ));
    }
    if bytes.len() < MEDIA_VIDEO_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MediaVideo payload shorter than 12-byte header",
        ));
    }
    let id_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let codec = VideoCodecId::try_from_u8(bytes[2])?;
    let flags = bytes[3];
    if (flags & !MEDIA_VIDEO_FLAG_KEYFRAME) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MediaVideo contains unknown reserved flags: 0x{flags:02x}"),
        ));
    }
    let pts_ms = u64::from_le_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let id_end = MEDIA_VIDEO_HEADER_LEN.checked_add(id_len).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "MediaVideo stream_id offset overflow")
    })?;
    if id_end > bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MediaVideo stream_id_len exceeds payload length",
        ));
    }
    let stream_id = std::str::from_utf8(&bytes[MEDIA_VIDEO_HEADER_LEN..id_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "MediaVideo stream_id not UTF-8"))?
        .to_string();
    validate_media_stream_id(&stream_id)?;
    let payload = bytes[id_end..].to_vec();
    Ok(MediaVideoFrame {
        stream_id,
        pts_ms,
        keyframe: (flags & MEDIA_VIDEO_FLAG_KEYFRAME) != 0,
        codec,
        payload,
    })
}

/// Pixel format carried inside an OS shared-memory texture slot (`ShmFrame`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShmPixelFormat {
    #[default]
    Rgba8,
    Bgra8,
}

impl ShmPixelFormat {
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Bgra8 => 4,
        }
    }

    pub fn to_u32(self) -> u32 {
        match self {
            Self::Rgba8 => 0,
            Self::Bgra8 => 1,
        }
    }

    pub fn try_from_u32(raw: u32) -> io::Result<Self> {
        match raw {
            0 => Ok(Self::Rgba8),
            1 => Ok(Self::Bgra8),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid ShmPixelFormat code: {other}"),
            )),
        }
    }
}

/// JSON payload for `FrameKind::ShmFrame (9)` notifying the host of a new texture frame
/// published inside an OS shared-memory ring slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShmFramePayload {
    pub shm_name: String,
    pub slot_id: u32,
    pub canvas_id: String,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub stride: u32,
    #[serde(default)]
    pub pixel_format: ShmPixelFormat,
}

impl ShmFramePayload {
    /// Validates `shmName`, `canvasId`, `slotId`, dimensions, stride alignment, and byte-size
    /// overflow / cap. Returns the validated byte size (`stride * height`) on success.
    pub fn validate(&self) -> io::Result<usize> {
        if !sanitize_shm_name(&self.shm_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid ShmFrame shmName: {:?}", self.shm_name),
            ));
        }
        if !sanitize_canvas_id(&self.canvas_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid ShmFrame canvasId: {:?}", self.canvas_id),
            ));
        }
        if self.slot_id >= MAX_SHM_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ShmFrame slotId {} exceeds cap {MAX_SHM_SLOTS}", self.slot_id),
            ));
        }
        if self.width == 0 || self.width > MAX_SHM_WIDTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ShmFrame width {} outside 1..={MAX_SHM_WIDTH}", self.width),
            ));
        }
        if self.height == 0 || self.height > MAX_SHM_HEIGHT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ShmFrame height {} outside 1..={MAX_SHM_HEIGHT}", self.height),
            ));
        }
        let bpp = self.pixel_format.bytes_per_pixel();
        let min_stride = self.width.checked_mul(bpp).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "ShmFrame min_stride overflow")
        })?;
        let max_stride = MAX_SHM_WIDTH.saturating_mul(bpp);
        if self.stride < min_stride || self.stride > max_stride || self.stride % bpp != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ShmFrame stride {} invalid for width {} (expected aligned {min_stride}..={max_stride})",
                    self.stride, self.width
                ),
            ));
        }
        let byte_len = (self.stride as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "ShmFrame byte size overflow")
            })?;
        if byte_len == 0 || byte_len > MAX_SHM_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ShmFrame byte size {byte_len} exceeds cap {MAX_SHM_FRAME_BYTES}"),
            ));
        }
        Ok(byte_len)
    }
}

/// Validates and encodes a `ShmFramePayload` as JSON for `FrameKind::ShmFrame (9)`.
pub fn encode_shm_frame(frame: &ShmFramePayload) -> io::Result<Vec<u8>> {
    frame.validate()?;
    encode_json(frame)
}

/// Decodes and strictly validates a `ShmFramePayload` from JSON bytes.
pub fn decode_shm_frame(bytes: &[u8]) -> io::Result<ShmFramePayload> {
    let payload: ShmFramePayload = decode_json(bytes)?;
    payload.validate()?;
    Ok(payload)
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

    #[tokio::test]
    async fn media_audio_video_and_shm_frame_roundtrip_and_bounds() {
        // 1. MediaAudio (kind = 7) roundtrip through binary framing.
        let audio = MediaAudioFrame {
            stream_id: "screen_audio-u1".into(),
            timestamp_ms: 123_456_789,
            flags: MEDIA_AUDIO_FLAG_SCREEN_AUDIO,
            payload: vec![0xAA, 0xBB, 0xCC, 0xDD],
        };
        let encoded_audio = encode_media_audio(&audio).expect("encode audio");
        let mut wire = Vec::new();
        write_frame(&mut wire, FrameKind::MediaAudio, 77, &encoded_audio)
            .await
            .expect("write audio frame");
        let mut cursor = Cursor::new(wire);
        let raw_audio = read_frame(&mut cursor).await.expect("read audio frame");
        assert_eq!(raw_audio.kind, FrameKind::MediaAudio);
        assert_eq!(raw_audio.req_id, 77);
        assert_eq!(decode_media_audio(&raw_audio.payload).unwrap(), audio);

        // Reject truncated / bad stream_id MediaAudio
        assert!(decode_media_audio(&[0u8; 4]).is_err());
        assert!(encode_media_audio(&MediaAudioFrame {
            stream_id: String::new(),
            timestamp_ms: 0,
            flags: 0,
            payload: vec![],
        })
        .is_err());
        assert!(encode_media_audio(&MediaAudioFrame {
            stream_id: "a".repeat(MAX_MEDIA_STREAM_ID_LEN + 1),
            timestamp_ms: 0,
            flags: 0,
            payload: vec![],
        })
        .is_err());

        // 2. MediaVideo (kind = 8) roundtrip for VP8 & H264 + bounds validation.
        for (codec, kf) in [(VideoCodecId::Vp8, true), (VideoCodecId::H264, false)] {
            let video = MediaVideoFrame {
                stream_id: "screen_video-u1".into(),
                pts_ms: 987_654,
                keyframe: kf,
                codec,
                payload: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42],
            };
            let encoded = encode_media_video(&video).expect("encode video");
            let mut wire = Vec::new();
            write_frame(&mut wire, FrameKind::MediaVideo, 88, &encoded)
                .await
                .expect("write video frame");
            let mut cursor = Cursor::new(wire);
            let raw = read_frame(&mut cursor).await.expect("read video frame");
            assert_eq!(raw.kind, FrameKind::MediaVideo);
            assert_eq!(decode_media_video(&raw.payload).unwrap(), video);
        }
        // Reject invalid codec id and reserved flag bits
        let mut bad_vid = encode_media_video(&MediaVideoFrame {
            stream_id: "screen_video-u1".into(),
            pts_ms: 1,
            keyframe: true,
            codec: VideoCodecId::Vp8,
            payload: vec![1, 2],
        })
        .unwrap();
        bad_vid[2] = 99;
        assert!(decode_media_video(&bad_vid).is_err());
        bad_vid[2] = VideoCodecId::Vp8 as u8;
        bad_vid[3] = 0x80; // unknown flag
        assert!(decode_media_video(&bad_vid).is_err());

        // 3. ShmFrame (kind = 9) roundtrip + strict sanitization & overflow rejection.
        let shm = ShmFramePayload {
            shm_name: "rushhush-shm-1234-screenshare-deadbeef".into(),
            slot_id: 1,
            canvas_id: "screenshare_preview".into(),
            width: 1280,
            height: 720,
            seq: 42,
            stride: 1280 * 4,
            pixel_format: ShmPixelFormat::Rgba8,
        };
        let encoded_shm = encode_shm_frame(&shm).expect("encode shm");
        let mut wire = Vec::new();
        write_frame(&mut wire, FrameKind::ShmFrame, 99, &encoded_shm)
            .await
            .expect("write shm frame");
        let mut cursor = Cursor::new(wire);
        let raw_shm = read_frame(&mut cursor).await.expect("read shm frame");
        assert_eq!(raw_shm.kind, FrameKind::ShmFrame);
        assert_eq!(decode_shm_frame(&raw_shm.payload).unwrap(), shm);

        // Reject path traversal / bad prefix / oversized dims / unaligned stride / overflow.
        for bad_name in [
            "../etc/passwd",
            "rushhush-shm-../evil",
            "other-prefix-123",
            "rushhush-shm-a/b",
            "rushhush-shm-a\\b",
            "rushhush-shm-",
        ] {
            let mut s = shm.clone();
            s.shm_name = bad_name.into();
            assert!(s.validate().is_err(), "expected bad shmName rejected: {bad_name}");
        }
        let mut bad_dims = shm.clone();
        bad_dims.width = MAX_SHM_WIDTH + 1;
        bad_dims.stride = bad_dims.width * 4;
        assert!(bad_dims.validate().is_err());

        // 7680 * 4320 * 4 = 132,710,400 > MAX_SHM_FRAME_BYTES (64 MiB) -> rejected!
        let mut over_cap = shm.clone();
        over_cap.width = 7680;
        over_cap.height = 4320;
        over_cap.stride = 7680 * 4;
        assert!(over_cap.validate().is_err());

        let mut bad_stride = shm.clone();
        bad_stride.stride = shm.width * 4 - 4;
        assert!(bad_stride.validate().is_err());

        let mut unaligned_stride = shm.clone();
        unaligned_stride.stride = shm.width * 4 + 2;
        assert!(unaligned_stride.validate().is_err());

        let mut bad_slot = shm.clone();
        bad_slot.slot_id = MAX_SHM_SLOTS;
        assert!(bad_slot.validate().is_err());
    }

    #[tokio::test]
    async fn v1_frame_kinds_1_to_6_remain_byte_compatible() {
        for (raw, kind) in [
            (1u8, FrameKind::Hello),
            (2u8, FrameKind::ControlReq),
            (3u8, FrameKind::ControlResp),
            (4u8, FrameKind::Event),
            (5u8, FrameKind::UiSpec),
            (6u8, FrameKind::UiAction),
            (7u8, FrameKind::MediaAudio),
            (8u8, FrameKind::MediaVideo),
            (9u8, FrameKind::ShmFrame),
        ] {
            assert_eq!(FrameKind::try_from_u8(raw).unwrap(), kind);
            assert_eq!(kind as u8, raw);
        }
    }
}
