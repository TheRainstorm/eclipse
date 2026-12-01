//! Authorization for temporary browser invitations.
//!
//! The registered native host owns an Owner for the life of its online registration.
//! Its local UI signs a fresh IssueChallenge only after explicit user approval.
//! A later browser transport must retain each challenge on the initiating connection,
//! check its approved HTTPS Origin, and bind the proven browser key to the peer's
//! end-to-end session. The one-time link secret is admission only: it is not a
//! device bearer, account password, or end-to-end media key. This module
//! opens no endpoint, issues no TURN credential and grants no account membership.
//!
//! The transport must hold the ViewLease until disconnect and stop host capture and
//! relay allocations on its cancellation. Policy writers should reconcile before
//! acknowledging a revocation; periodic reconciliation also covers out-of-process edits.
#![allow(dead_code, reason = "internal model awaiting the browser transport")]

use super::accounts::{AccessSnapshot, BrowserIdentity, Store};
use crate::device_trust::{PermissionDetails, Permissions, PublicDevice};
use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{runtime::Handle, sync::watch, task::JoinHandle, time::Instant};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_LIFETIME: Duration = Duration::from_secs(15 * 60);
pub const MAX_BROWSER_SHARE_SECONDS: u32 = 60 * 60;
const CLAIM_WINDOW: Duration = Duration::from_secs(2 * 60);
const CHALLENGE_TTL: Duration = Duration::from_secs(30);
const MAX_INVITATIONS: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserShareProfile {
    pub monitor: Option<String>,
    pub bounds: Option<[u32; 2]>,
    pub fps: Option<u32>,
    pub bitrate: Option<BrowserShareBitrate>,
    pub control: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserShareBitrate {
    pub target_kbps: u32,
    pub peak_kbps: Option<u32>,
}

impl BrowserShareProfile {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.monitor.as_ref().is_none_or(|name| !name.is_empty()
            && name.len() <= 384 && !name.chars().any(char::is_control)), "分享显示器名称无效");
        crate::native_quality::Request {
            fps: self.fps.unwrap_or(30),
            bounds: self.bounds,
            bitrate_kbps: self.bitrate.map(|bitrate| bitrate.target_kbps),
            codec: None,
        }.validate()?;
        if let Some(bitrate) = self.bitrate {
            ensure!(bitrate.peak_kbps.is_none_or(|peak| {
                (bitrate.target_kbps..=crate::native_quality::MAX_BITRATE_KBPS).contains(&peak)
            }), "分享峰值码率无效");
        }
        Ok(())
    }

    pub(crate) fn permissions(&self) -> Permissions {
        if self.control {
            Permissions::CONTROL.with_details(PermissionDetails {
                keyboard: true, mouse: true, ..Default::default()
            })
        } else {
            Permissions::VIEW
        }
    }

    pub(crate) fn apply(&self, sharing: &mut crate::native::SharingConfig) -> Result<()> {
        use crate::native::CaptureSource;
        sharing.source = match (&sharing.source, &self.monitor) {
            (CaptureSource::Desktop { initial_monitor }, requested) => requested.as_ref()
                .or(initial_monitor.as_ref()).map_or(CaptureSource::Primary, |name| CaptureSource::Monitor(name.clone())),
            (CaptureSource::Monitor(current), Some(requested)) if current == requested => sharing.source.clone(),
            (_, Some(_)) => anyhow::bail!("已选显示器超出主机当前的共享范围"),
            (_, None) => sharing.source.clone(),
        };
        if let Some(fps) = self.fps {
            sharing.fps = fps;
        }
        if let Some(bitrate) = self.bitrate {
            sharing.bitrate_kbps = bitrate.target_kbps;
            sharing.rate_control = bitrate.peak_kbps.map_or(uu_media::encoder::RateControl::Cbr,
                |peak_kbps| uu_media::encoder::RateControl::Vbr { peak_kbps });
        }
        sharing.allow_input &= self.control;
        sharing.clipboard = None;
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Audience {
    FirstBrowser,
    Device(String),
}

fn random_secret() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0; 32]);
    OsRng.fill_bytes(bytes.as_mut());
    Zeroizing::new(hex::encode(bytes.as_ref()))
}

pub(crate) struct Invitation {
    pub id: Uuid,
    pub target: String,
    pub claim_by: Instant,
    pub view_until: Instant,
    // Deliberately neither Debug nor Serialize. Only the owner's link creation
    // response may carry this single-purpose secret.
    pub secret: Zeroizing<String>,
}

pub(crate) struct IssueChallenge {
    pub(super) id:Uuid,
    owner_instance: Uuid,
    audience: Audience,
    lifetime: Duration,
    scoped: bool,
    permissions: Permissions,
    challenge_by: Instant,
    message: Vec<u8>,
}

pub(crate) struct ClaimChallenge {
    id: Uuid,
    registry: Uuid,
    viewer: PublicDevice,
    target: String,
    challenge_by: Instant,
    message: Vec<u8>,
}

impl IssueChallenge {
    pub fn signing_bytes(&self) -> &[u8] {
        &self.message
    }
}
impl ClaimChallenge {
    pub fn signing_bytes(&self) -> &[u8] {
        &self.message
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewerBinding {
    Guest,
    Enrolled([u8; 32]),
}
fn viewer_binding(policy: &AccessSnapshot, viewer: &str, host: &str) -> Option<ViewerBinding> {
    if viewer == host {
        return None;
    }
    match policy.browser_identity(viewer) {
        BrowserIdentity::Unknown => Some(ViewerBinding::Guest),
        BrowserIdentity::Enrolled { digest, .. } if policy.allowed(viewer, host) => {
            Some(ViewerBinding::Enrolled(digest))
        }
        _ => None,
    }
}

enum Phase {
    Offered {
        secret_digest: [u8; 32],
    },
    Viewing {
        viewer: String,
        binding: ViewerBinding,
        cancelled: watch::Sender<bool>,
    },
}
struct Grant {
    id: Uuid,
    owner_instance: Uuid,
    owner_digest: [u8; 32],
    audience: Audience,
    scoped: bool,
    permissions: Permissions,
    phase: Phase,
    deadline: Instant,
    view_until: Instant,
    timer: JoinHandle<()>,
}
impl Drop for Grant {
    fn drop(&mut self) {
        self.timer.abort();
        if let Phase::Viewing { cancelled, .. } = &self.phase {
            cancelled.send_replace(true);
        }
    }
}

struct Book {
    service: String,
    id: Uuid,
    store: Store,
    runtime: Handle,
    // A host can own at most one unclaimed or active invitation.
    grants: Mutex<HashMap<String, Grant>>,
}
impl Book {
    fn authorized(policy: &AccessSnapshot, host: &str, stamp: [u8; 32]) -> bool {
        matches!(policy.browser_identity(host), BrowserIdentity::Enrolled {digest,can_host:true} if digest==stamp)
    }

    fn remove(&self, target: &str, id: Uuid) {
        let mut grants = self.grants.lock().unwrap();
        if grants.get(target).is_some_and(|g| g.id == id) {
            grants.remove(target);
        }
    }

    fn timer(self: &Arc<Self>, target: &str, id: Uuid, deadline: Instant) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let target = target.to_owned();
        self.runtime.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(book) = weak.upgrade() {
                let mut grants = book.grants.lock().unwrap();
                if grants
                    .get(&target)
                    .is_some_and(|g| g.id == id && Instant::now() >= g.deadline)
                {
                    grants.remove(&target);
                }
            }
        })
    }

    fn reconcile(&self) -> Result<()> {
        let mut grants = self.grants.lock().unwrap();
        if grants.is_empty() {
            return Ok(());
        }
        let policy = match self.store.access_snapshot() {
            Ok(policy) => policy,
            Err(e) => {
                grants.clear();
                return Err(e);
            }
        };
        let now = Instant::now();
        grants.retain(|target, g| {
            now < g.deadline
                && Self::authorized(&policy, target, g.owner_digest)
                && match &g.phase {
                    Phase::Offered { .. } => match &g.audience {
                        Audience::FirstBrowser => true,
                        Audience::Device(viewer) => {
                            viewer_binding(&policy, viewer, target).is_some()
                        }
                    },
                    Phase::Viewing {
                        viewer, binding, ..
                    } => viewer_binding(&policy, viewer, target) == Some(*binding),
                }
        });
        Ok(())
    }
}

pub(crate) struct Owner {
    instance: Uuid,
    book: Weak<Book>,
    card: PublicDevice,
    target: String,
    digest: [u8; 32],
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(book) = self.book.upgrade() {
            let mut grants = book.grants.lock().unwrap();
            if grants
                .get(&self.target)
                .is_some_and(|g| g.owner_instance == self.instance)
            {
                grants.remove(&self.target);
            }
        }
    }
}

pub(crate) struct ViewLease {
    id: Uuid,
    target: String,
    viewer: String,
    permissions: Permissions,
    expires: Instant,
    book: Weak<Book>,
    cancelled: watch::Receiver<bool>,
}
impl ViewLease {
    pub(super) fn cancellation(&self)->watch::Receiver<bool>{self.cancelled.clone()}
    pub fn target(&self) -> &str {
        &self.target
    }
    pub fn browser(&self) -> &str {
        &self.viewer
    }
    pub fn permissions(&self) -> crate::device_trust::Permissions {
        self.permissions
    }
    pub fn active(&self) -> bool {
        !*self.cancelled.borrow() && Instant::now() < self.expires
    }
    pub async fn ended(&mut self) {
        if self.active() {
            tokio::select! { _=self.cancelled.wait_for(|v|*v)=>{}, _=tokio::time::sleep_until(self.expires)=>{} }
        }
    }
}
impl Drop for ViewLease {
    fn drop(&mut self) {
        if let Some(book) = self.book.upgrade() {
            book.remove(&self.target, self.id);
        }
    }
}

pub(crate) struct BrowserGrants {
    book: Arc<Book>,
    policy_watch: JoinHandle<()>,
}
impl Drop for BrowserGrants {
    fn drop(&mut self) {
        self.policy_watch.abort();
        self.book.grants.lock().unwrap().clear();
    }
}

impl BrowserGrants {
    pub fn new(service: &str, store: Store) -> Result<Self> {
        let url = url::Url::parse(service)?;
        ensure!(
            url.scheme() == "wss"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a WSS service origin"
        );
        let runtime =
            Handle::try_current().context("browser grants require a running Tokio runtime")?;
        let book = Arc::new(Book {
            service: url.origin().ascii_serialization(),
            id: Uuid::new_v4(),
            store,
            runtime,
            grants: Mutex::default(),
        });
        let weak = Arc::downgrade(&book);
        let policy_watch = book.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(book) = weak.upgrade() else { break };
                if !book.grants.lock().unwrap().is_empty() {
                    let _ = tokio::task::spawn_blocking(move || book.reconcile()).await;
                }
            }
        });
        Ok(Self { book, policy_watch })
    }

    /// Attach only to an authenticated, online host registration. Dropping its
    /// handle invalidates that instance's grant even after a rapid reconnect.
    pub fn owner(&self, bearer: &str, card: PublicDevice) -> Result<Owner> {
        self.owner_instance(bearer,card,Uuid::new_v4())
    }

    pub(super) fn owner_instance(&self,bearer:&str,card:PublicDevice,instance:Uuid)->Result<Owner> {
        card.validate()?;
        let target = card.id();
        let policy = self.book.store.access_snapshot()?;
        let who = policy.authenticate(bearer)?;
        ensure!(
            who.device == target && who.permissions.host,
            "hosting denied"
        );
        let digest = Sha256::digest(bearer.as_bytes()).into();
        Ok(Owner {
            instance,
            book: Arc::downgrade(&self.book),
            card,
            target,
            digest,
        })
    }

    fn check_owner(&self, owner: &Owner, policy: &AccessSnapshot) -> Result<()> {
        ensure!(
            Weak::ptr_eq(&owner.book, &Arc::downgrade(&self.book))
                && Book::authorized(policy, &owner.target, owner.digest),
            "hosting denied"
        );
        Ok(())
    }

    pub fn prepare(
        &self,
        owner: &Owner,
        audience: Audience,
        lifetime: Duration,
        scope: Option<(&BrowserShareProfile, &str)>,
    ) -> Result<IssueChallenge> {
        let policy = self.book.store.access_snapshot()?;
        self.check_owner(owner, &policy)?;
        let maximum = if let Some((profile, _)) = scope {
            profile.validate()?;
            Duration::from_secs(u64::from(MAX_BROWSER_SHARE_SECONDS))
        } else {
            MAX_LIFETIME
        };
        ensure!(!lifetime.is_zero() && lifetime <= maximum, "invalid invitation lifetime");
        if let Audience::Device(id) = &audience {
            ensure!(
                id.len() == 64
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                    && viewer_binding(&policy, id, &owner.target).is_some(),
                "ineligible recipient"
            );
        }
        let id=Uuid::new_v4();
        let nonce = random_secret();
        let message = if let Some((profile, origin)) = scope {
            serde_json::to_vec(&("eclipse-browser-issue-v2", &self.book.service, self.book.id,
                owner.instance, &owner.target, &audience, "screen", lifetime.as_nanos() as u64,
                nonce.as_str(), id, profile, origin))?
        } else {
            serde_json::to_vec(&("eclipse-browser-issue-v1", &self.book.service, self.book.id,
                owner.instance, &owner.target, &audience, "view", lifetime.as_nanos() as u64,
                nonce.as_str(), id))?
        };
        Ok(IssueChallenge {
            id,
            owner_instance: owner.instance,
            audience,
            lifetime,
            scoped: scope.is_some(),
            permissions: scope.map_or(Permissions::VIEW, |(profile, _)| profile.permissions()),
            challenge_by: Instant::now() + CHALLENGE_TTL,
            message,
        })
    }

    pub fn issue(
        &self,
        owner: &Owner,
        challenge: IssueChallenge,
        proof: &str,
    ) -> Result<Invitation> {
        let mut grants = self.book.grants.lock().unwrap();
        let policy = self.book.store.access_snapshot()?;
        self.check_owner(owner, &policy)?;
        ensure!(
            owner.instance == challenge.owner_instance && Instant::now() < challenge.challenge_by,
            "invalid owner approval"
        );
        owner.card.verify(&challenge.message, proof)?;
        if let Audience::Device(id) = &challenge.audience {
            ensure!(
                viewer_binding(&policy, id, &owner.target).is_some(),
                "ineligible recipient"
            );
        }
        let now = Instant::now();
        grants.retain(|_, g| g.deadline > now);
        ensure!(
            grants.len() < MAX_INVITATIONS && !grants.contains_key(&owner.target),
            "invitation already active or at capacity"
        );
        let id = challenge.id;
        let secret = random_secret();
        let claim_by = if challenge.scoped { now + challenge.lifetime }
            else { now + challenge.lifetime.min(CLAIM_WINDOW) };
        let view_until = now + challenge.lifetime;
        grants.insert(
            owner.target.clone(),
            Grant {
                id,
                owner_instance: owner.instance,
                owner_digest: owner.digest,
                audience: challenge.audience,
                scoped: challenge.scoped,
                permissions: challenge.permissions,
                phase: Phase::Offered {
                    secret_digest: Sha256::digest(secret.as_bytes()).into(),
                },
                deadline: claim_by,
                view_until,
                timer: self.book.timer(&owner.target, id, claim_by),
            },
        );
        Ok(Invitation {
            id,
            target: owner.target.clone(),
            secret,
            claim_by,
            view_until,
        })
    }

    /// A per-connection object, retained by the transport, not guest-supplied
    /// state. Presentation of the link alone does not reserve a viewing slot.
    pub fn challenge(
        &self,
        target: &str,
        id: Uuid,
        secret: &str,
        viewer: PublicDevice,
    ) -> Result<ClaimChallenge> {
        ensure!(secret.len() == 64, "invalid invitation");
        viewer.validate()?;
        let grants = self.book.grants.lock().unwrap();
        let g = grants.get(target).context("invalid invitation")?;
        let hash: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
        ensure!(
            g.id == id
                && matches!(&g.phase, Phase::Offered{secret_digest} if bool::from(secret_digest.ct_eq(&hash)))
                && Instant::now() < g.deadline,
            "invalid invitation"
        );
        let browser = viewer.id();
        let policy = self.book.store.access_snapshot()?;
        ensure!(
            Book::authorized(&policy, target, g.owner_digest)
                && viewer_binding(&policy, &browser, target).is_some()
                && !matches!(&g.audience,Audience::Device(allowed) if allowed!=&browser),
            "invalid invitation"
        );
        let message = serde_json::to_vec(&(
            if g.scoped { "eclipse-browser-redeem-v2" } else { "eclipse-browser-redeem-v1" },
            &self.book.service,
            self.book.id,
            id,
            target,
            &browser,
            if g.scoped { "screen" } else { "view" },
            random_secret().as_str(),
        ))?;
        Ok(ClaimChallenge {
            id,
            registry: self.book.id,
            viewer,
            target: target.into(),
            challenge_by: g.deadline.min(Instant::now() + CHALLENGE_TTL),
            message,
        })
    }

    pub fn redeem(&self, challenge: ClaimChallenge, proof: &str) -> Result<ViewLease> {
        ensure!(
            self.book.id == challenge.registry && Instant::now() < challenge.challenge_by,
            "invalid invitation"
        );
        challenge.viewer.verify(&challenge.message, proof)?;
        let mut grants = self.book.grants.lock().unwrap();
        let g = grants
            .get_mut(&challenge.target)
            .context("invalid invitation")?;
        let browser = challenge.viewer.id();
        let policy = self.book.store.access_snapshot()?;
        let binding =
            viewer_binding(&policy, &browser, &challenge.target).context("invalid invitation")?;
        ensure!(
            g.id == challenge.id
                && matches!(g.phase, Phase::Offered { .. })
                && Instant::now() < g.deadline
                && Book::authorized(&policy, &challenge.target, g.owner_digest)
                && !matches!(&g.audience,Audience::Device(id) if id!=&browser),
            "invalid invitation"
        );
        let (stop, cancelled) = watch::channel(false);
        g.deadline = g.view_until;
        g.timer.abort();
        g.timer = self.book.timer(&challenge.target, g.id, g.deadline);
        g.phase = Phase::Viewing {
            viewer: browser.clone(),
            binding,
            cancelled: stop,
        };
        Ok(ViewLease {
            id: g.id,
            target: challenge.target,
            viewer: browser,
            permissions: g.permissions,
            expires: g.deadline,
            book: Arc::downgrade(&self.book),
            cancelled,
        })
    }

    pub(super) fn current(&self,owner:&Owner)->Option<Uuid>{
        let grants=self.book.grants.lock().unwrap();
        grants.get(&owner.target).filter(|g|g.owner_instance==owner.instance && Instant::now()<g.deadline).map(|g|g.id)
    }
    pub fn revoke(&self, owner: &Owner, id: Uuid) -> Result<()> {
        let policy = self.book.store.access_snapshot()?;
        self.check_owner(owner, &policy)?;
        let mut grants = self.book.grants.lock().unwrap();
        ensure!(
            grants
                .get(&owner.target)
                .is_some_and(|g| g.id == id && g.owner_instance == owner.instance),
            "invitation not owned"
        );
        grants.remove(&owner.target);
        Ok(())
    }

    pub fn reconcile(&self) -> Result<()> {
        self.book.reconcile()
    }
}

#[cfg(test)]
mod tests;
