//! Owner-only decisions. A pending prompt is never an access grant.
use super::{AuthIo, PairingControl, Rejection};
use crate::device_trust::PublicDevice;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    sync::Mutex,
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

#[derive(Default)]
pub(super) struct Inbox(Mutex<Option<Decision>>);

impl PairingControl {
    /// Only the owning desktop may read or answer this, never host_admin.
    pub fn assistance_review(&self) -> Option<AssistanceReview> {
        let mut slot = self.assistance_inbox.0.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|d| d.reply.is_closed() || Instant::now() >= d.until)
        {
            slot.take();
        }
        slot.as_ref().map(|d| d.prompt.clone())
    }

    pub fn review_assistance(&self, id: Uuid, allow: bool) -> Result<()> {
        let mut slot = self.assistance_inbox.0.lock().unwrap();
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
        let (reply, answer) = oneshot::channel();
        let id = Uuid::new_v4();
        let wait = Duration::from_secs(90);
        *self.assistance_inbox.0.lock().unwrap() = Some(Decision {
            prompt: AssistanceReview { id, device },
            reply,
            until: Instant::now() + wait,
        });
        let allowed = tokio::select! {
            biased;
            _ = io.receive() => false,
            result = tokio::time::timeout(wait, answer) => matches!(result, Ok(Ok(true))),
        };
        self.assistance_inbox.0.lock().unwrap().take();
        ensure!(allowed && self.is_open(), Rejection::AssistanceDeclined);
        Ok(())
    }
}
