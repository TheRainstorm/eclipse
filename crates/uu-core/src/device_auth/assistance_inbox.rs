//! Owner-only decisions. A pending prompt is never an access grant.
use super::{AuthIo, PairingControl, Rejection};
use crate::device_trust::PublicDevice;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistanceReview {
    pub id: Uuid,
    pub device: PublicDevice,
}

struct Decision {
    prompt: AssistanceReview,
    reply: oneshot::Sender<bool>,
    until: Instant,
}

/// A notification on one authenticated signaling socket. It carries no grant
/// or password. The local address selects the matching owner credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistanceNotice {
    pub id: Uuid,
    pub address: String,
    pub requester: String,
}

struct Notice {
    message: AssistanceNotice,
    socket: Weak<()>,
    received: Instant,
}

#[derive(Default)]
pub(super) struct Inbox {
    decision: Mutex<Option<Decision>>,
    notice: Mutex<Option<Notice>>,
}

impl PairingControl {
    pub(crate) fn notify_assistance(&self, address: &str, requester: &str, socket: &Arc<()>) {
        let Some(requester) = crate::internet::assistance_code::target(requester) else {
            return;
        };
        let mut slot = self.assistance_inbox.notice.lock().unwrap();
        // Bound even a misbehaving server, including across multiple listeners.
        if slot
            .as_ref()
            .is_some_and(|n| n.received.elapsed() < Duration::from_secs(30))
        {
            return;
        }
        *slot = Some(Notice {
            message: AssistanceNotice {
                id: Uuid::new_v4(),
                address: address.into(),
                requester,
            },
            socket: Arc::downgrade(socket),
            received: Instant::now(),
        });
    }

    pub fn assistance_notice(&self) -> Option<AssistanceNotice> {
        let mut slot = self.assistance_inbox.notice.lock().unwrap();
        if slot.as_ref().is_some_and(|n| {
            n.socket.upgrade().is_none() || n.received.elapsed() >= Duration::from_secs(60)
        }) {
            slot.take();
        }
        slot.as_ref().map(|n| n.message.clone())
    }

    /// Only the owning desktop may read or answer this, never host_admin.
    pub fn assistance_review(&self) -> Option<AssistanceReview> {
        let mut slot = self.assistance_inbox.decision.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|d| d.reply.is_closed() || Instant::now() >= d.until)
        {
            slot.take();
        }
        slot.as_ref().map(|d| d.prompt.clone())
    }

    pub fn review_assistance(&self, id: Uuid, allow: bool) -> Result<()> {
        let mut slot = self.assistance_inbox.decision.lock().unwrap();
        ensure!(
            slot.as_ref()
                .is_some_and(|d| d.prompt.id == id && Instant::now() < d.until),
            "{}",
            uu_i18n::text("这次协助请求已结束")
        );
        let decision = slot.take().unwrap();
        decision
            .reply
            .send(allow)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::text("这次协助请求已结束")))
    }

    /// Called only after the password and the requesting device's signature
    /// have both been verified on this connection. Dropping the future closes
    /// the receiver, invalidating replies even if the UI still has a snapshot.
    pub(super) async fn confirm_assistance(
        &self,
        device: PublicDevice,
        io: &mut dyn AuthIo,
    ) -> Result<()> {
        let _slot = self.reserve()?;
        self.assistance_inbox.notice.lock().unwrap().take();
        let (reply, answer) = oneshot::channel();
        let id = Uuid::new_v4();
        let wait = Duration::from_secs(90);
        *self.assistance_inbox.decision.lock().unwrap() = Some(Decision {
            prompt: AssistanceReview { id, device },
            reply,
            until: Instant::now() + wait,
        });
        let allowed = tokio::select! {
            biased;
            _ = io.receive() => false,
            result = tokio::time::timeout(wait, answer) => matches!(result, Ok(Ok(true))),
        };
        self.assistance_inbox.decision.lock().unwrap().take();
        ensure!(allowed && self.is_open(), Rejection::AssistanceDeclined);
        Ok(())
    }
}

#[test]
fn assistance_notices_expire_with_the_socket_and_never_approve() {
    let pairing = PairingControl::new(tokio::sync::mpsc::unbounded_channel().0);
    let socket = Arc::new(());
    pairing.notify_assistance("first", "arbitrary text", &socket);
    assert!(pairing.assistance_notice().is_none());
    pairing.notify_assistance("first", "123456789", &socket);
    let notice = pairing.assistance_notice().unwrap();
    pairing.notify_assistance("second", "456789012", &socket);
    assert_eq!(pairing.assistance_notice(), Some(notice.clone()));
    assert!(pairing.review_assistance(notice.id, true).is_err());
    drop(socket);
    assert!(pairing.assistance_notice().is_none());
    let next = Arc::new(());
    pairing.notify_assistance("second", "456789012", &next);
    pairing
        .assistance_inbox
        .notice
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .received -= Duration::from_secs(60);
    assert!(pairing.assistance_notice().is_none());
}
