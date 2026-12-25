use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PROTOCOL_VERSION: u8 = 2;
pub const MAX_FRAME_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    X1 = 3,
    X2 = 4,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::X1),
            4 => Some(Self::X2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEventData {
    pub vk: u16,
    pub scan: u16,
    pub is_up: bool,
    pub is_extended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseEventData {
    Move { dx: i16, dy: i16 },
    Button { button: MouseButton, is_up: bool },
    Wheel { delta: i16, horizontal: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NetMessage {
    /// Master -> Client 握手
    Hello {
        version: u8,
        device_name: String,
        pairing_key: String,
    },
    /// Client -> Master 握手响应
    Welcome {
        version: u8,
        accepted: bool,
        device_name: String,
        reason: String,
    },
    /// Master -> Client 转发键盘事件（紧凑高频，6 字节）
    KeyEvent(KeyEventData),
    /// Master -> Client 转发鼠标事件（紧凑高频，3~5 字节）
    MouseEvent(MouseEventData),
    /// Master -> Client 切换控制状态（用于触发受控端右上角 2 秒浮窗）
    ControlState {
        active_on_remote: bool,
        controller_name: String,
        target_name: String,
    },
    /// Master -> Client 释放所有已按下键盘键和鼠标键（防止切换/断连卡键）
    ReleaseAllInputs,
    /// 心跳保活
    Ping(u64),
    Pong(u64),
}

/// 局域网 UDP 自动发现广播包
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DiscoveryPacket {
    /// 主控端寻找在线受控端
    DiscoverRequest { from_name: String },
    /// 受控端回应自身信息
    DiscoverResponse {
        device_name: String,
        tcp_port: u16,
        requires_key: bool,
    },
}

/// 高速二进制帧格式：
///   0x01 = 极速 KeyEvent（6 字节）
///   0x02 = JSON 控制帧（5 字节头 + UTF-8 JSON）
///   0x03 = 极速 MouseMove（5 字节：kind + dx i16 + dy i16）
///   0x04 = 极速 MouseButton（3 字节：kind + button u8 + is_up u8）
///   0x05 = 极速 MouseWheel（4 字节：kind + delta i16 + horizontal u8）
pub async fn write_message<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &NetMessage,
) -> std::io::Result<()> {
    match msg {
        NetMessage::KeyEvent(ev) => {
            let mut buf = [0u8; 6];
            buf[0] = 0x01;
            buf[1..3].copy_from_slice(&ev.vk.to_le_bytes());
            buf[3..5].copy_from_slice(&ev.scan.to_le_bytes());
            let mut flags = 0u8;
            if ev.is_up {
                flags |= 0x01;
            }
            if ev.is_extended {
                flags |= 0x02;
            }
            buf[5] = flags;
            writer.write_all(&buf).await?;
            writer.flush().await
        }
        NetMessage::MouseEvent(MouseEventData::Move { dx, dy }) => {
            let mut buf = [0u8; 5];
            buf[0] = 0x03;
            buf[1..3].copy_from_slice(&dx.to_le_bytes());
            buf[3..5].copy_from_slice(&dy.to_le_bytes());
            writer.write_all(&buf).await?;
            writer.flush().await
        }
        NetMessage::MouseEvent(MouseEventData::Button { button, is_up }) => {
            let buf = [0x04, *button as u8, if *is_up { 1 } else { 0 }];
            writer.write_all(&buf).await?;
            writer.flush().await
        }
        NetMessage::MouseEvent(MouseEventData::Wheel { delta, horizontal }) => {
            let mut buf = [0u8; 4];
            buf[0] = 0x05;
            buf[1..3].copy_from_slice(&delta.to_le_bytes());
            buf[3] = if *horizontal { 1 } else { 0 };
            writer.write_all(&buf).await?;
            writer.flush().await
        }
        _ => {
            let payload = serde_json::to_vec(msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if payload.len() > MAX_FRAME_LEN {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "frame too large",
                ));
            }
            let mut header = [0u8; 5];
            header[0] = 0x02;
            header[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            writer.write_all(&header).await?;
            writer.write_all(&payload).await?;
            writer.flush().await
        }
    }
}

pub async fn read_message<R: AsyncReadExt + Unpin>(reader: &mut R) -> std::io::Result<NetMessage> {
    let mut kind = [0u8; 1];
    reader.read_exact(&mut kind).await?;
    match kind[0] {
        0x01 => {
            let mut buf = [0u8; 5];
            reader.read_exact(&mut buf).await?;
            let vk = u16::from_le_bytes([buf[0], buf[1]]);
            let scan = u16::from_le_bytes([buf[2], buf[3]]);
            let flags = buf[4];
            Ok(NetMessage::KeyEvent(KeyEventData {
                vk,
                scan,
                is_up: (flags & 0x01) != 0,
                is_extended: (flags & 0x02) != 0,
            }))
        }
        0x02 => {
            let mut len_buf = [0u8; 4];
            reader.read_exact(&mut len_buf).await?;
            let len = u32::from_le_bytes(len_buf) as usize;
            if len > MAX_FRAME_LEN {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "frame exceeds max size",
                ));
            }
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).await?;
            serde_json::from_slice(&payload)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }
        0x03 => {
            let mut buf = [0u8; 4];
            reader.read_exact(&mut buf).await?;
            let dx = i16::from_le_bytes([buf[0], buf[1]]);
            let dy = i16::from_le_bytes([buf[2], buf[3]]);
            Ok(NetMessage::MouseEvent(MouseEventData::Move { dx, dy }))
        }
        0x04 => {
            let mut buf = [0u8; 2];
            reader.read_exact(&mut buf).await?;
            let button = MouseButton::from_u8(buf[0]).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid mouse button")
            })?;
            Ok(NetMessage::MouseEvent(MouseEventData::Button {
                button,
                is_up: buf[1] != 0,
            }))
        }
        0x05 => {
            let mut buf = [0u8; 3];
            reader.read_exact(&mut buf).await?;
            let delta = i16::from_le_bytes([buf[0], buf[1]]);
            let horizontal = buf[2] != 0;
            Ok(NetMessage::MouseEvent(MouseEventData::Wheel {
                delta,
                horizontal,
            }))
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown frame kind: 0x{other:02X}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip_key_and_mouse_fast_paths() {
        let mut buf = Vec::new();
        let ev = KeyEventData {
            vk: 0x41,
            scan: 0x1E,
            is_up: false,
            is_extended: true,
        };
        write_message(&mut buf, &NetMessage::KeyEvent(ev))
            .await
            .unwrap();
        assert_eq!(buf.len(), 6);

        write_message(
            &mut buf,
            &NetMessage::MouseEvent(MouseEventData::Move { dx: -14, dy: 27 }),
        )
        .await
        .unwrap();
        write_message(
            &mut buf,
            &NetMessage::MouseEvent(MouseEventData::Button {
                button: MouseButton::X2,
                is_up: false,
            }),
        )
        .await
        .unwrap();
        write_message(
            &mut buf,
            &NetMessage::MouseEvent(MouseEventData::Wheel {
                delta: -120,
                horizontal: true,
            }),
        )
        .await
        .unwrap();

        let mut slice = &buf[..];
        assert!(matches!(
            read_message(&mut slice).await.unwrap(),
            NetMessage::KeyEvent(d) if d == ev
        ));
        assert!(matches!(
            read_message(&mut slice).await.unwrap(),
            NetMessage::MouseEvent(MouseEventData::Move { dx: -14, dy: 27 })
        ));
        assert!(matches!(
            read_message(&mut slice).await.unwrap(),
            NetMessage::MouseEvent(MouseEventData::Button {
                button: MouseButton::X2,
                is_up: false
            })
        ));
        assert!(matches!(
            read_message(&mut slice).await.unwrap(),
            NetMessage::MouseEvent(MouseEventData::Wheel {
                delta: -120,
                horizontal: true
            })
        ));
    }

    #[tokio::test]
    async fn roundtrip_control_state() {
        let mut buf = Vec::new();
        let msg = NetMessage::ControlState {
            active_on_remote: true,
            controller_name: "主电脑".into(),
            target_name: "副电脑".into(),
        };
        write_message(&mut buf, &msg).await.unwrap();
        let mut slice = &buf[..];
        match read_message(&mut slice).await.unwrap() {
            NetMessage::ControlState {
                active_on_remote,
                controller_name,
                target_name,
            } => {
                assert!(active_on_remote);
                assert_eq!(controller_name, "主电脑");
                assert_eq!(target_name, "副电脑");
            }
            _ => panic!("expected ControlState"),
        }
    }
}
