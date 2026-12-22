use rosc::encoder;
use rosc::{OscMessage, OscPacket, OscType};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

/// VRChat チャットボックスの文字数上限
pub const CHATBOX_MAX_CHARS: usize = 144;
/// 進捗表示の OSC 送信間隔
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum VRChatError {
    SocketError(String),
    SendError(String),
}

impl std::fmt::Display for VRChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VRChatError::SocketError(msg) => write!(f, "Socket error: {}", msg),
            VRChatError::SendError(msg) => write!(f, "Send error: {}", msg),
        }
    }
}

impl std::error::Error for VRChatError {}

pub struct VRChatClient {
    pub target_addr: String,
}

impl VRChatClient {
    pub fn new() -> Self {
        Self {
            target_addr: "127.0.0.1:9000".to_string(),
        }
    }

    /// Send a message to VRChat via OSC (/chatbox/input)
    pub fn send_message(&self, message: &str) -> Result<(), VRChatError> {
        self.send(&build_chatbox_packet(message, true))
    }

    /// 進捗表示。通知音は鳴らさない
    pub fn send_progress(&self, message: &str) -> Result<(), VRChatError> {
        self.send(&build_chatbox_packet(message, false))
    }

    /// アバターパラメーターを送る(`addr` は `/avatar/parameters/<名前>`)
    pub fn send_parameter(&self, addr: &str, value: OscType) -> Result<(), VRChatError> {
        self.send(&build_parameter_packet(addr, value))
    }

    fn send(&self, packet: &OscPacket) -> Result<(), VRChatError> {
        let socket = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| VRChatError::SocketError(format!("Failed to bind socket: {}", e)))?;

        let msg_buf = encoder::encode(packet)
            .map_err(|e| VRChatError::SendError(format!("Failed to encode OSC message: {}", e)))?;

        socket
            .send_to(&msg_buf, &self.target_addr)
            .map_err(|e| VRChatError::SendError(format!("Failed to send OSC message: {}", e)))?;

        Ok(())
    }
}

impl Default for VRChatClient {
    fn default() -> Self {
        Self::new()
    }
}

fn build_chatbox_packet(text: &str, notify: bool) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: "/chatbox/input".to_string(),
        args: vec![
            OscType::String(text.to_string()),
            OscType::Bool(true),   // immediate
            OscType::Bool(notify), // notify sound
        ],
    })
}

/// UTF-8 の文字境界を守り、144 文字を超えたら末尾を `…` にする
pub fn truncate_chatbox_text(text: &str) -> String {
    let count = text.chars().count();
    if count <= CHATBOX_MAX_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(CHATBOX_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

/// 進捗の OSC 送信を 2 秒間隔かつ同一文の再送なしに抑える
#[derive(Debug, Default)]
pub struct ChatboxProgressGate {
    last_sent_at: Option<Instant>,
    last_text: String,
}

impl ChatboxProgressGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// 送ってよければ true。送ると決めた文と時刻を記録する
    pub fn allow(&mut self, text: &str, now: Instant) -> bool {
        if text.is_empty() || text == self.last_text {
            return false;
        }
        if let Some(last) = self.last_sent_at
            && now.saturating_duration_since(last) < PROGRESS_MIN_INTERVAL
        {
            return false;
        }
        self.last_sent_at = Some(now);
        self.last_text = text.to_string();
        true
    }
}

fn build_parameter_packet(addr: &str, value: OscType) -> OscPacket {
    OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args: vec![value],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosc::decoder;

    #[test]
    fn test_build_chatbox_packet_roundtrip() {
        let packet = build_chatbox_packet("こんにちは", true);
        let encoded = encoder::encode(&packet).unwrap();
        let (_, decoded) = decoder::decode_udp(&encoded).unwrap();

        match decoded {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, "/chatbox/input");
                assert_eq!(msg.args[0], OscType::String("こんにちは".to_string()));
                assert_eq!(msg.args[1], OscType::Bool(true));
                assert_eq!(msg.args[2], OscType::Bool(true));
            }
            _ => panic!("expected OscPacket::Message"),
        }
    }

    #[test]
    fn test_progress_packet_has_notify_false() {
        let packet = build_chatbox_packet("考えています...", false);
        match packet {
            OscPacket::Message(msg) => {
                assert_eq!(msg.args[2], OscType::Bool(false));
            }
            _ => panic!("expected OscPacket::Message"),
        }
    }

    #[test]
    fn test_truncate_chatbox_text_respects_utf8_chars() {
        assert_eq!(truncate_chatbox_text("短い"), "短い");
        let ascii = "a".repeat(144);
        assert_eq!(truncate_chatbox_text(&ascii), ascii);
        let long_ascii = "a".repeat(145);
        let truncated = truncate_chatbox_text(&long_ascii);
        assert_eq!(truncated.chars().count(), 144);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().filter(|c| *c == 'a').count(), 143);

        let jp = "あ".repeat(150);
        let truncated_jp = truncate_chatbox_text(&jp);
        assert_eq!(truncated_jp.chars().count(), 144);
        assert!(truncated_jp.ends_with('…'));
        assert!(truncated_jp.is_char_boundary(truncated_jp.len()));

        // 絵文字も 1 文字として数える
        let emoji = "😀".repeat(145);
        let truncated_emoji = truncate_chatbox_text(&emoji);
        assert_eq!(truncated_emoji.chars().count(), 144);
        assert!(truncated_emoji.ends_with('…'));
    }

    #[test]
    fn test_progress_gate_throttles_and_dedups() {
        let mut gate = ChatboxProgressGate::new();
        let t0 = Instant::now();
        assert!(gate.allow("考えています...", t0));
        // 同じ文は送らない
        assert!(!gate.allow("考えています...", t0 + Duration::from_secs(3)));
        // 2 秒未満は送らない
        assert!(!gate.allow("🔍 Web検索中...", t0 + Duration::from_millis(1999)));
        // 2 秒経てば新しい文を送る
        assert!(gate.allow("🔍 Web検索中...", t0 + Duration::from_secs(2)));
        assert!(!gate.allow("🔍 Web検索中...", t0 + Duration::from_secs(5)));
        assert!(gate.allow("✍️ 回答を作成中...", t0 + Duration::from_secs(4)));
    }

    /// バイト列を直接確かめる: アドレスと型タグは 4 バイト境界まで 0 で埋め、値はビッグエンディアン
    #[test]
    fn test_parameter_packet_bytes() {
        let enc =
            |v| encoder::encode(&build_parameter_packet("/avatar/parameters/Hat", v)).unwrap();
        // "/avatar/parameters/Hat" は 22 バイト → 0 を足して 24
        let mut addr = b"/avatar/parameters/Hat".to_vec();
        addr.extend([0, 0]);
        let mut int = addr.clone();
        int.extend(b",i\0\0");
        int.extend(200i32.to_be_bytes());
        assert_eq!(enc(OscType::Int(200)), int);
        let mut float = addr.clone();
        float.extend(b",f\0\0");
        float.extend((-0.5f32).to_be_bytes());
        assert_eq!(enc(OscType::Float(-0.5)), float);
        let mut t = addr.clone();
        t.extend(b",T\0\0");
        assert_eq!(enc(OscType::Bool(true)), t);
        let mut f = addr.clone();
        f.extend(b",F\0\0");
        assert_eq!(enc(OscType::Bool(false)), f);
        assert!(enc(OscType::Int(1)).len() % 4 == 0);
    }
}
