use super::*;
use crate::{
    device_trust::{Permissions, TrustStore},
    internet::accounts::{Action, Permissions as AccountPermissions, Role},
};
use std::{path::PathBuf, sync::Barrier};

const HOST_ACCOUNT: &str = "owner@example.test";
const PASSWORD: &str = "ephemeral test credential";
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Lab {
    _dir: Temp,
    db: Store,
    host_key: TrustStore,
    host_token: Zeroizing<String>,
    broker: Arc<BrowserGrants>,
    owner: Owner,
}
impl Lab {
    fn new() -> Self {
        let dir =
            Temp(std::env::temp_dir().join(format!("eclipse-browser-grants-{}", Uuid::new_v4())));
        let host_key = TrustStore::open(dir.0.join("host")).unwrap();
        let db = Store::new(dir.0.join("accounts.json"));
        db.bootstrap(HOST_ACCOUNT, PASSWORD).unwrap();
        let host_token = random_secret();
        let card = host_key.card("Owner");
        db.enroll(HOST_ACCOUNT, PASSWORD, &card.id(), &card.name, &host_token)
            .unwrap();
        let broker =
            Arc::new(BrowserGrants::new("wss://owned.example.test:9443", db.clone()).unwrap());
        let owner = broker.owner(&host_token, card).unwrap();
        Self {
            _dir: dir,
            db,
            host_key,
            host_token,
            broker,
            owner,
        }
    }
    fn browser(&self, name: &str) -> TrustStore {
        TrustStore::open(self._dir.0.join(name)).unwrap()
    }
    fn invite(&self, aud: Audience, ttl: Duration) -> Invitation {
        let challenge = self.broker.prepare(&self.owner, aud, ttl, None).unwrap();
        let proof = self.host_key.sign(challenge.signing_bytes());
        self.broker.issue(&self.owner, challenge, &proof).unwrap()
    }
    fn challenge(&self, invite: &Invitation, user: &TrustStore) -> Result<ClaimChallenge> {
        self.broker.challenge(
            &invite.target,
            invite.id,
            &invite.secret,
            user.card("Browser"),
        )
    }
    fn enroll(&self, email: &str, key: &TrustStore) -> Zeroizing<String> {
        let token = random_secret();
        let card = key.card("Browser");
        self.db
            .enroll(email, PASSWORD, &card.id(), &card.name, &token)
            .unwrap();
        token
    }
    fn mutate(&self, action: Action) {
        self.db.manage(HOST_ACCOUNT, PASSWORD, action).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_use_holder_link_atomically_binds_exactly_one_proven_browser() {
    let lab = Lab::new();
    let invite = lab.invite(Audience::FirstBrowser, MAX_LIFETIME);
    assert_eq!(invite.secret.len(), 64);
    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    let clients = [lab.browser("first"), lab.browser("second")];
    for browser in &clients {
        let challenge = lab.challenge(&invite, browser).unwrap();
        let signature = browser.sign(challenge.signing_bytes());
        let broker = lab.broker.clone();
        let gate = barrier.clone();
        tasks.push(tokio::task::spawn_blocking(move || {
            gate.wait();
            broker.redeem(challenge, &signature)
        }));
    }
    let mut leases = Vec::new();
    for task in tasks {
        if let Ok(result) = task.await.unwrap() {
            leases.push(result);
        }
    }
    assert_eq!(leases.len(), 1);
    let mut lease = leases.pop().unwrap();
    assert!(clients
        .iter()
        .any(|b| b.card("Test").id() == lease.browser()));
    assert_eq!(lease.target(), invite.target);
    assert_eq!(lease.permissions(), Permissions::VIEW);
    assert!(lease.active());
    // Invited browsers acquire no account identity or reusable signaling credential.
    assert!(lab.db.authenticate(&invite.secret).is_err());
    assert!(matches!(
        lab.db
            .access_snapshot()
            .unwrap()
            .browser_identity(lease.browser()),
        BrowserIdentity::Unknown
    ));
    assert!(lab.challenge(&invite, &clients[0]).is_err());
    lab.broker.revoke(&lab.owner, invite.id).unwrap();
    lease.ended().await;
    assert!(!lease.active());
    let fresh = lab.invite(Audience::FirstBrowser, MAX_LIFETIME);
    drop(lease);
    assert!(
        lab.challenge(&fresh, &clients[1]).is_ok(),
        "stale lease drop must not retire a later grant"
    );
    assert!(lab.challenge(&invite, &clients[0]).is_err());
}

#[tokio::test]
async fn scoped_share_uses_the_configured_deadline_and_limited_input() {
    let lab = Lab::new();
    let options = BrowserShareProfile {
        monitor: Some("fixture-output".into()), bounds: Some([640, 360]), fps: Some(30),
        bitrate: Some(BrowserShareBitrate { target_kbps: 1_000, peak_kbps: Some(1_500) }),
        control: true,
    };
    let start = Instant::now();
    let challenge = lab.broker.prepare(&lab.owner, Audience::FirstBrowser, Duration::from_secs(180),
        Some((&options, "https://controller.example.test"))).unwrap();
    let proof = lab.host_key.sign(challenge.signing_bytes());
    let invite = lab.broker.issue(&lab.owner, challenge, &proof).unwrap();
    assert_eq!(invite.claim_by, invite.view_until);
    assert!(invite.claim_by >= start + Duration::from_secs(180));
    let browser = lab.browser("controlled");
    let claim = lab.challenge(&invite, &browser).unwrap();
    let proof = browser.sign(claim.signing_bytes());
    let lease = lab.broker.redeem(claim, &proof).unwrap();
    let rights = lease.permissions().details();
    assert!(rights.mouse && rights.keyboard && !rights.gamepad && !rights.clipboard && !rights.manage_server);
    assert!(lease.active());
    assert!(lab.challenge(&invite, &browser).is_err());
}

#[tokio::test]
async fn both_signatures_service_target_and_recipient_are_bound() {
    let lab = Lab::new();
    let first = lab.browser("expected");
    let wrong = lab.browser("other");
    let card = first.card("Expected");
    assert!(lab.broker.owner(&lab.host_token, card.clone()).is_err());
    let a = lab
        .broker
        .prepare(&lab.owner, Audience::FirstBrowser, MAX_LIFETIME, None)
        .unwrap();
    assert!(lab.broker.issue(&lab.owner, a, &"00".repeat(64)).is_err());
    let a = lab
        .broker
        .prepare(&lab.owner, Audience::FirstBrowser, MAX_LIFETIME, None)
        .unwrap();
    let old = lab.host_key.sign(a.signing_bytes());
    let newer = lab
        .broker
        .prepare(&lab.owner, Audience::Device(card.id()), MAX_LIFETIME, None)
        .unwrap();
    assert!(lab.broker.issue(&lab.owner, newer, &old).is_err());
    assert!(lab
        .broker
        .prepare(
            &lab.owner,
            Audience::FirstBrowser,
            MAX_LIFETIME + Duration::from_secs(1),
            None,
        )
        .is_err());
    let invite = lab.invite(Audience::Device(card.id()), MAX_LIFETIME);
    assert!(lab.challenge(&invite, &wrong).is_err());
    assert!(lab
        .broker
        .challenge(&card.id(), invite.id, &invite.secret, card.clone())
        .is_err());
    assert!(lab
        .broker
        .challenge(&invite.target, invite.id, &random_secret(), card.clone())
        .is_err());

    let first_challenge = lab.challenge(&invite, &first).unwrap();
    let old = first.sign(first_challenge.signing_bytes());
    let second = lab.challenge(&invite, &first).unwrap();
    assert!(lab.broker.redeem(second, &old).is_err());
    let wrong_signature = wrong.sign(first_challenge.signing_bytes());
    assert!(lab
        .broker
        .redeem(first_challenge, &wrong_signature)
        .is_err());
    let foreign = BrowserGrants::new("wss://separate.example.test", lab.db.clone()).unwrap();
    assert!(foreign
        .prepare(&lab.owner, Audience::FirstBrowser, MAX_LIFETIME, None)
        .is_err());
    let claim = lab.challenge(&invite, &first).unwrap();
    let proof = first.sign(claim.signing_bytes());
    assert!(foreign.redeem(claim, &proof).is_err());
    let claim = lab.challenge(&invite, &first).unwrap();
    let proof = first.sign(claim.signing_bytes());
    let lease = lab.broker.redeem(claim, &proof).unwrap();
    assert_eq!(lease.browser(), card.id());
    drop(lab.owner);
    assert!(!lease.active());
}

#[tokio::test]
async fn account_policy_and_identity_revocation_apply_at_issue_claim_and_during_view() {
    let lab = Lab::new();
    let foreign = "other@example.test";
    lab.mutate(Action::CreateAccount {
        email: foreign.into(),
        password: PASSWORD.into(),
        role: Role::Member,
        permissions: AccountPermissions::default(),
    });
    let outsider = lab.browser("outside");
    let _token = lab.enroll(foreign, &outsider);
    let granted = lab.browser("allowed");
    let _token = lab.enroll(HOST_ACCOUNT, &granted);
    let invite = lab.invite(Audience::FirstBrowser, MAX_LIFETIME);
    assert!(lab.challenge(&invite, &outsider).is_err());
    let claim = lab.challenge(&invite, &granted).unwrap();
    lab.mutate(Action::SetZone {
        email: HOST_ACCOUNT.into(),
        zone: "lan".into(),
        within: false,
    });
    let sig = granted.sign(claim.signing_bytes());
    assert!(
        lab.broker.redeem(claim, &sig).is_err(),
        "policy is reread at redemption"
    );
    lab.mutate(Action::SetZone {
        email: HOST_ACCOUNT.into(),
        zone: "lan".into(),
        within: true,
    });
    let claim = lab.challenge(&invite, &granted).unwrap();
    let sig = granted.sign(claim.signing_bytes());
    let mut lease = lab.broker.redeem(claim, &sig).unwrap();
    lab.mutate(Action::RevokeDevice {
        device: grant_id(&granted),
    });
    lab.broker.reconcile().unwrap();
    lease.ended().await;
    assert!(!lease.active());
    let second = lab.invite(Audience::FirstBrowser, MAX_LIFETIME);
    assert!(
        lab.challenge(&second, &granted).is_err(),
        "a revoked ID is not a new guest"
    );
    let pending = lab.browser("pending");
    lab.mutate(Action::PermitDevice {
        email: HOST_ACCOUNT.into(),
        device: grant_id(&pending),
        name: "Pending".into(),
        zone: "lan".into(),
    });
    assert!(
        lab.challenge(&second, &pending).is_err(),
        "a pending enrollment requires its account admission"
    );
    let unknown = lab.browser("new");
    let claim = lab.challenge(&second, &unknown).unwrap();
    let sig = unknown.sign(claim.signing_bytes());
    let mut lease = lab.broker.redeem(claim, &sig).unwrap();
    lab.mutate(Action::RevokeDevice {
        device: lab.host_key.card("Owner").id(),
    });
    tokio::time::timeout(Duration::from_secs(4), lease.ended())
        .await
        .unwrap();
    assert!(
        !lease.active(),
        "host revocation is also observed without a transport hook"
    );
    assert!(lab
        .broker
        .prepare(&lab.owner, Audience::FirstBrowser, MAX_LIFETIME, None)
        .is_err());
}
fn grant_id(key: &TrustStore) -> String {
    key.card("Browser").id()
}

#[tokio::test]
async fn expiration_releases_unused_and_active_slots_without_incoming_operations() {
    let lab = Lab::new();
    let browser = lab.browser("viewer");
    let first = lab.invite(Audience::FirstBrowser, Duration::from_millis(220));
    let stale = lab.challenge(&first, &browser).unwrap();
    let sig = browser.sign(stale.signing_bytes());
    tokio::time::sleep_until(first.claim_by + Duration::from_millis(20)).await;
    assert!(lab.broker.book.grants.lock().unwrap().is_empty());
    assert!(lab.broker.redeem(stale, &sig).is_err());
    let second = lab.invite(Audience::FirstBrowser, Duration::from_millis(250));
    let c = lab.challenge(&second, &browser).unwrap();
    let sig = browser.sign(c.signing_bytes());
    let mut active = lab.broker.redeem(c, &sig).unwrap();
    tokio::time::timeout(Duration::from_secs(2), active.ended())
        .await
        .unwrap();
    assert!(!active.active());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(lab.broker.book.grants.lock().unwrap().is_empty());
    assert!(lab.challenge(&second, &browser).is_err());
}

#[tokio::test]
async fn a_disabled_recipient_loses_the_offer_even_with_an_explicit_directional_grant() {
    let lab = Lab::new();
    let member = "approved@example.test";
    lab.mutate(Action::CreateAccount {
        email: member.into(),
        password: PASSWORD.into(),
        role: Role::Member,
        permissions: AccountPermissions::default(),
    });
    let browser = lab.browser("permitted");
    let token = lab.enroll(member, &browser);
    let browser_id = grant_id(&browser);
    let foreign_owner = lab
        .broker
        .owner(&token, browser.card("Other host"))
        .unwrap();
    lab.mutate(Action::SetDeviceGrant {
        source: browser_id.clone(),
        target: lab.owner.target.clone(),
        allow: true,
    });
    let invite = lab.invite(Audience::Device(browser_id), MAX_LIFETIME);
    assert_eq!(
        invite.view_until - invite.claim_by,
        MAX_LIFETIME - CLAIM_WINDOW
    );
    assert!(lab.broker.revoke(&foreign_owner, invite.id).is_err());
    let claim = lab.challenge(&invite, &browser).unwrap();
    let sig = browser.sign(claim.signing_bytes());
    lab.mutate(Action::SetAccount {
        email: member.into(),
        role: Role::Member,
        permissions: AccountPermissions::default(),
        enabled: false,
    });
    lab.broker.reconcile().unwrap();
    assert!(lab.broker.book.grants.lock().unwrap().is_empty());
    assert!(lab.broker.redeem(claim, &sig).is_err());
    let next = lab.invite(Audience::FirstBrowser, MAX_LIFETIME);
    assert!(lab.challenge(&next, &browser).is_err());
    let guest = lab.browser("unregistered");
    let claim = lab.challenge(&next, &guest).unwrap();
    let sig = guest.sign(claim.signing_bytes());
    let lease = lab.broker.redeem(claim, &sig).unwrap();
    drop(lease);
    assert!(lab.broker.book.grants.lock().unwrap().is_empty());
    assert!(lab.challenge(&next, &guest).is_err());
}
