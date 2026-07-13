use std::fmt;

use serde_json::Value;

use crate::secure::{SecureReader, SecureWriter};

/// Hard cap on a single message payload (decoded JSON). Bounds memory use when a
/// peer announces a length; also the ceiling for clipboard payloads.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

/// Fixed message header size: 1 type byte + 4-byte big-endian length.
const HEADER_LEN: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    Handshake = 1,
    HandshakeAck = 2,
    KeyEvent = 3,
    MouseMove = 4,
    MouseButton = 5,
    MouseScroll = 6,
    SwitchToClient = 7,
    SwitchToServer = 8,
    Heartbeat = 9,
    ClipboardData = 10,
    // Remote desktop (rd) messages.
    FrameBegin = 11,
    FrameTile = 12,
    FrameEnd = 13,
    FrameAck = 14,
    PointerAbs = 15,
}

impl MessageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Handshake),
            2 => Some(Self::HandshakeAck),
            3 => Some(Self::KeyEvent),
            4 => Some(Self::MouseMove),
            5 => Some(Self::MouseButton),
            6 => Some(Self::MouseScroll),
            7 => Some(Self::SwitchToClient),
            8 => Some(Self::SwitchToServer),
            9 => Some(Self::Heartbeat),
            10 => Some(Self::ClipboardData),
            11 => Some(Self::FrameBegin),
            12 => Some(Self::FrameTile),
            13 => Some(Self::FrameEnd),
            14 => Some(Self::FrameAck),
            15 => Some(Self::PointerAbs),
            _ => None,
        }
    }

    /// Messages whose payload is raw bytes, not JSON. Pixel data in JSON would
    /// mean base64 (+33% and an extra copy), so frame tiles go on the wire raw.
    pub fn is_binary(&self) -> bool {
        matches!(self, Self::FrameTile)
    }
}

impl fmt::Display for MessageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub msg_type: MessageType,
    pub payload: Value,
    /// Raw payload for binary message types (`MessageType::is_binary`);
    /// empty for JSON messages.
    pub bin: Vec<u8>,
}

impl Message {
    fn json(msg_type: MessageType, payload: Value) -> Self {
        Self {
            msg_type,
            payload,
            bin: Vec::new(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        if self.msg_type.is_binary() {
            let mut buf = Vec::with_capacity(HEADER_LEN + self.bin.len());
            buf.push(self.msg_type as u8);
            buf.extend_from_slice(&(self.bin.len() as u32).to_be_bytes());
            buf.extend_from_slice(&self.bin);
            return buf;
        }
        let payload_bytes =
            serde_json::to_vec(&self.payload).expect("payload is always serializable");
        let mut buf = Vec::with_capacity(HEADER_LEN + payload_bytes.len());
        buf.push(self.msg_type as u8);
        buf.extend_from_slice(&(payload_bytes.len() as u32).to_be_bytes());
        buf.extend_from_slice(&payload_bytes);
        buf
    }

    /// Decode a message from a buffer. Returns (message, bytes_consumed) or None if incomplete.
    pub fn decode(data: &[u8]) -> anyhow::Result<Option<(Self, usize)>> {
        if data.len() < HEADER_LEN {
            return Ok(None);
        }
        let msg_type_byte = data[0];
        let payload_len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
        if payload_len > MAX_PAYLOAD {
            anyhow::bail!(
                "payload length {} exceeds maximum {}",
                payload_len,
                MAX_PAYLOAD
            );
        }
        if data.len() < HEADER_LEN + payload_len {
            return Ok(None);
        }
        let msg_type = MessageType::from_u8(msg_type_byte)
            .ok_or_else(|| anyhow::anyhow!("Invalid message type: {}", msg_type_byte))?;
        if msg_type.is_binary() {
            let bin = data[HEADER_LEN..HEADER_LEN + payload_len].to_vec();
            return Ok(Some((
                Self {
                    msg_type,
                    payload: Value::Null,
                    bin,
                },
                HEADER_LEN + payload_len,
            )));
        }
        let payload: Value = serde_json::from_slice(&data[HEADER_LEN..HEADER_LEN + payload_len])?;
        Ok(Some((
            Self::json(msg_type, payload),
            HEADER_LEN + payload_len,
        )))
    }

    pub fn handshake(name: &str, screen_width: i32, screen_height: i32) -> Self {
        Self::json(
            MessageType::Handshake,
            serde_json::json!({
                "name": name,
                "screen_width": screen_width,
                "screen_height": screen_height,
            }),
        )
    }

    pub fn handshake_ack(position: &str, server_width: i32, server_height: i32) -> Self {
        Self::json(
            MessageType::HandshakeAck,
            serde_json::json!({
                "position": position,
                "server_width": server_width,
                "server_height": server_height,
            }),
        )
    }

    pub fn key_event(code: u16, value: i32) -> Self {
        Self::json(
            MessageType::KeyEvent,
            serde_json::json!({"code": code, "value": value}),
        )
    }

    pub fn mouse_move(x: i32, y: i32, dx: i32, dy: i32) -> Self {
        Self::json(
            MessageType::MouseMove,
            serde_json::json!({"x": x, "y": y, "dx": dx, "dy": dy}),
        )
    }

    pub fn mouse_button(button: u16, value: i32) -> Self {
        Self::json(
            MessageType::MouseButton,
            serde_json::json!({"button": button, "value": value}),
        )
    }

    pub fn mouse_scroll(dx: i32, dy: i32) -> Self {
        Self::json(
            MessageType::MouseScroll,
            serde_json::json!({"dx": dx, "dy": dy}),
        )
    }

    pub fn switch_to_client(entry_x: i32, entry_y: i32) -> Self {
        Self::json(
            MessageType::SwitchToClient,
            serde_json::json!({"entry_x": entry_x, "entry_y": entry_y}),
        )
    }

    pub fn switch_to_server() -> Self {
        Self::json(MessageType::SwitchToServer, serde_json::json!({}))
    }

    pub fn heartbeat() -> Self {
        Self::json(MessageType::Heartbeat, serde_json::json!({}))
    }

    pub fn clipboard_data(content: &str) -> Self {
        Self::json(
            MessageType::ClipboardData,
            serde_json::json!({"content": content}),
        )
    }

    // --- Remote desktop (rd) messages ---

    /// Announces a frame. `keyframe` frames carry the full screen; the viewer
    /// must (re)allocate its framebuffer when `width`/`height` change.
    pub fn frame_begin(seq: u64, width: u32, height: u32, keyframe: bool) -> Self {
        Self::json(
            MessageType::FrameBegin,
            serde_json::json!({
                "seq": seq,
                "width": width,
                "height": height,
                "keyframe": keyframe,
            }),
        )
    }

    /// A frame tile with raw binary payload (see `rd::encode` for the layout).
    pub fn frame_tile(bin: Vec<u8>) -> Self {
        Self {
            msg_type: MessageType::FrameTile,
            payload: Value::Null,
            bin,
        }
    }

    pub fn frame_end(seq: u64) -> Self {
        Self::json(MessageType::FrameEnd, serde_json::json!({"seq": seq}))
    }

    pub fn frame_ack(seq: u64) -> Self {
        Self::json(MessageType::FrameAck, serde_json::json!({"seq": seq}))
    }

    /// Absolute pointer position, normalized to 0..=65535 on both axes.
    pub fn pointer_abs(x: u16, y: u16) -> Self {
        Self::json(MessageType::PointerAbs, serde_json::json!({"x": x, "y": y}))
    }
}

/// Reads length-framed [`Message`]s off the encrypted [`SecureReader`].
pub struct ProtocolReader {
    reader: SecureReader,
    buffer: Vec<u8>,
}

impl ProtocolReader {
    pub fn new(reader: SecureReader) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
        }
    }

    pub async fn receive(&mut self) -> anyhow::Result<Option<Message>> {
        loop {
            if let Some((msg, consumed)) = Message::decode(&self.buffer)? {
                self.buffer.drain(..consumed);
                return Ok(Some(msg));
            }
            match self.reader.read_chunk().await? {
                Some(plaintext) => self.buffer.extend_from_slice(&plaintext),
                None => return Ok(None),
            }
        }
    }

    /// Drain any additional complete messages already decrypted into the buffer,
    /// without performing another network read.
    pub fn receive_all_buffered(&mut self) -> Vec<Message> {
        let mut messages = Vec::new();
        while let Ok(Some((msg, consumed))) = Message::decode(&self.buffer) {
            self.buffer.drain(..consumed);
            messages.push(msg);
        }
        messages
    }
}

/// Writes length-framed [`Message`]s into the encrypted [`SecureWriter`].
pub struct ProtocolWriter {
    writer: SecureWriter,
}

impl ProtocolWriter {
    pub fn new(writer: SecureWriter) -> Self {
        Self { writer }
    }

    pub async fn send(&mut self, msg: &Message) -> anyhow::Result<()> {
        let data = msg.encode();
        self.writer.write_all(&data).await?;
        Ok(())
    }

    pub async fn flush(&mut self) -> anyhow::Result<()> {
        self.writer.flush().await?;
        Ok(())
    }
}
