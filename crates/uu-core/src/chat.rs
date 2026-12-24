//! Real-time bidirectional text chat between Controller (Client) and Host.
//!
//! Messages flow over the existing WebRTC SCTP native control channel (`Packet::ChatMessage`),
//! working for both regular connections and one-time remote assistance sessions, and across
//! both foreground hosting and Windows background service (`EclipseRemoteHost`) hosting.
use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};
use tokio::sync::mpsc;

pub const MAX_MESSAGE_BYTES: usize = 2000;
pub const MAX_HISTORY: usize = 200;

/// Normalizes and validates user-entered chat text.
pub fn sanitize_message(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    ensure!(!trimmed.is_empty(), "{}", uu_i18n::text("消息内容不能为空"));
    ensure!(
        trimmed.len() <= MAX_MESSAGE_BYTES,
        "{}",
        uu_i18n::text("单条消息过长（最多 2000 字节）")
    );
    Ok(trimmed.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub id: u64,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub peer_name: String,
    pub from_host: bool,
    pub text: String,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatTarget {
    pub session_id: String,
    pub peer_name: String,
}

/// Host-side bounded message store shared across active sessions and exposed to
/// both the foreground GUI and the Windows background service IPC (`host_admin`).
#[derive(Default)]
pub struct HostStore {
    next_id: AtomicU64,
    latest_client_id: AtomicU64,
    messages: Mutex<VecDeque<ChatMessage>>,
}

impl HostStore {
    fn next_message_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn push_client_message(
        &self,
        session_id: String,
        peer_name: String,
        text: String,
        timestamp_ms: u64,
    ) -> ChatMessage {
        let id = self.next_message_id();
        let ts = if timestamp_ms > 0 {
            timestamp_ms
        } else {
            crate::time::now_ms()
        };
        let msg = ChatMessage {
            id,
            session_id,
            peer_name,
            from_host: false,
            text,
            timestamp_ms: ts,
        };
        let mut guard = self.messages.lock().unwrap();
        if guard.len() >= MAX_HISTORY {
            guard.pop_front();
        }
        guard.push_back(msg.clone());
        drop(guard);
        self.latest_client_id.store(id, Ordering::Release);
        msg
    }

    pub fn push_host_message(
        &self,
        session_id: String,
        peer_name: String,
        text: String,
    ) -> ChatMessage {
        let id = self.next_message_id();
        let msg = ChatMessage {
            id,
            session_id,
            peer_name,
            from_host: true,
            text,
            timestamp_ms: crate::time::now_ms(),
        };
        let mut guard = self.messages.lock().unwrap();
        if guard.len() >= MAX_HISTORY {
            guard.pop_front();
        }
        guard.push_back(msg.clone());
        msg
    }

    pub fn latest_id(&self) -> u64 {
        self.next_id.load(Ordering::Acquire)
    }

    pub fn latest_client_id(&self) -> u64 {
        self.latest_client_id.load(Ordering::Acquire)
    }

    /// Returns all messages with `id > after_id`, along with `(latest_id, latest_client_id)`.
    pub fn poll_since(&self, after_id: u64) -> (Vec<ChatMessage>, u64, u64) {
        let guard = self.messages.lock().unwrap();
        let delta = guard
            .iter()
            .filter(|m| m.id > after_id)
            .cloned()
            .collect();
        (
            delta,
            self.next_id.load(Ordering::Acquire),
            self.latest_client_id.load(Ordering::Acquire),
        )
    }

    pub fn snapshot(&self) -> Vec<ChatMessage> {
        self.messages.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear(&self) {
        self.messages.lock().unwrap().clear();
    }
}

/// Outgoing client chat payload queued for the SCTP control channel.
#[derive(Clone, Debug)]
pub struct OutgoingMessage {
    pub id: u64,
    pub text: String,
    pub timestamp_ms: u64,
}

/// Client-side live chat handle attached to `MediaStats`.
#[derive(Default)]
pub struct Client {
    supported: AtomicBool,
    next_local_id: AtomicU64,
    unread: AtomicU64,
    latest_incoming_id: AtomicU64,
    messages: Mutex<VecDeque<ChatMessage>>,
    sender: Mutex<Option<mpsc::Sender<OutgoingMessage>>>,
}

impl Client {
    pub fn advertise_supported(&self) {
        self.supported.store(true, Ordering::Release);
    }

    pub fn supported(&self) -> bool {
        self.supported.load(Ordering::Acquire)
    }

    pub fn attach(&self) -> mpsc::Receiver<OutgoingMessage> {
        let (tx, rx) = mpsc::channel(32);
        *self.sender.lock().unwrap() = Some(tx);
        rx
    }

    pub fn retire(&self) {
        self.sender.lock().unwrap().take();
    }

    pub fn send(&self, raw_text: &str) -> Result<ChatMessage> {
        let text = sanitize_message(raw_text)?;
        let tx = self
            .sender
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("{}", uu_i18n::text("控制通道尚未就绪，暂时无法发送消息")))?;
        let id = self.next_local_id.fetch_add(1, Ordering::AcqRel) + 1;
        let timestamp_ms = crate::time::now_ms();
        tx.try_send(OutgoingMessage {
            id,
            text: text.clone(),
            timestamp_ms,
        })
        .map_err(|_| anyhow!("{}", uu_i18n::text("消息发送队列已满或连接已断开")))?;

        let msg = ChatMessage {
            id,
            session_id: String::new(),
            peer_name: String::new(),
            from_host: false,
            text,
            timestamp_ms,
        };
        let mut guard = self.messages.lock().unwrap();
        if guard.len() >= MAX_HISTORY {
            guard.pop_front();
        }
        guard.push_back(msg.clone());
        Ok(msg)
    }

    pub fn receive_from_host(&self, id: u64, raw_text: String, timestamp_ms: u64) {
        self.supported.store(true, Ordering::Release);
        let Ok(text) = sanitize_message(&raw_text) else {
            return;
        };
        let ts = if timestamp_ms > 0 {
            timestamp_ms
        } else {
            crate::time::now_ms()
        };
        let mut guard = self.messages.lock().unwrap();
        // Deduplicate if the host delivered the same message id across multiple display channels.
        if id > 0 && guard.iter().any(|m| m.from_host && m.id == id) {
            return;
        }
        if guard.len() >= MAX_HISTORY {
            guard.pop_front();
        }
        guard.push_back(ChatMessage {
            id,
            session_id: String::new(),
            peer_name: String::new(),
            from_host: true,
            text,
            timestamp_ms: ts,
        });
        drop(guard);
        self.unread.fetch_add(1, Ordering::AcqRel);
        if id > 0 {
            self.latest_incoming_id.store(id, Ordering::Release);
        } else {
            self.latest_incoming_id.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn snapshot(&self) -> Vec<ChatMessage> {
        self.messages.lock().unwrap().iter().cloned().collect()
    }

    pub fn latest_incoming(&self) -> Option<ChatMessage> {
        self.messages
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m.from_host)
            .cloned()
    }

    pub fn unread(&self) -> u64 {
        self.unread.load(Ordering::Acquire)
    }

    pub fn mark_read(&self) {
        self.unread.store(0, Ordering::Release);
    }

    pub fn clear(&self) {
        self.messages.lock().unwrap().clear();
        self.unread.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_chars_preserves_newlines_and_rejects_empty() {
        assert!(sanitize_message("   \n\t  ").is_err());
        assert_eq!(
            sanitize_message("  你好\r\n世界\x00! ").unwrap(),
            "你好\n世界!"
        );
        let too_long = "a".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(sanitize_message(&too_long).is_err());
    }

    #[test]
    fn client_deduplicates_host_messages_and_tracks_unread() {
        let client = Client::default();
        let mut rx = client.attach();
        let sent = client.send("请点一下确认").unwrap();
        assert!(!sent.from_host);
        let wired = rx.try_recv().unwrap();
        assert_eq!(wired.text, "请点一下确认");

        client.receive_from_host(7, "好的，已点击".into(), 12345);
        client.receive_from_host(7, "好的，已点击".into(), 12345);
        assert_eq!(client.unread(), 1);
        assert_eq!(client.snapshot().len(), 2);

        client.mark_read();
        assert_eq!(client.unread(), 0);
    }

    #[test]
    fn host_store_tracks_client_messages_and_incremental_polls() {
        let store = HostStore::default();
        let m1 = store.push_client_message("s1".into(), "Alice".into(), "hello".into(), 100);
        let m2 = store.push_host_message("s1".into(), "Alice".into(), "hi!".into());
        assert_eq!(store.latest_id(), m2.id);
        assert_eq!(store.latest_client_id(), m1.id);

        let (delta, latest, latest_client) = store.poll_since(m1.id);
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].text, "hi!");
        assert_eq!(latest, m2.id);
        assert_eq!(latest_client, m1.id);
    }
}
