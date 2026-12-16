//! Authenticated account control and device-bound signaling on the TLS listener.
use super::{Endpoint, HttpRequest, Membership, Request, State};
use crate::{
    device_trust::PublicDevice,
    internet::accounts::{AccessSnapshot, Action, Principal, Store, View},
};
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, time::timeout};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlRequest {
    Enroll {
        email: String,
        password: String,
        card: PublicDevice,
        proof: String,
        bearer: String,
    },
    Claim {
        email: String,
        card: PublicDevice,
        proof: String,
        bearer: String,
    },
    Manage {
        email: String,
        password: String,
        action: Action,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlEvent {
    Challenge {
        nonce: String,
    },
    Enrolled {
        token: String,
    },
    Managed {
        view: View,
    },
    Error {
        code: String,
    },
}

/// The socket's random nonce binds enrollment and token replacement to this exchange.
pub fn enrollment_proof_message(
    nonce: &str,
    email: &str,
    card: &PublicDevice,
    bearer: &str,
) -> Vec<u8> {
    uu_proto::auth::enrollment_proof(nonce,email,&card.id(),bearer)
}

pub(super) struct Service {
    store: Store,
    pub(super) origins: std::collections::HashSet<String>,
    attempts: Mutex<HashMap<String, (Instant, u8)>>,
    password_workers: Arc<Semaphore>,
}

#[derive(Clone)]
pub(super) struct Binding {
    service: Arc<Service>,
    token: Arc<Zeroizing<String>>,
    pub(super) device: String,
}

impl Binding {
    /// An authenticated request to display the owner's local panel. No password,
    /// media allocation or information about the target comes back to the caller.
    pub(super) fn request_assistance(&self, state: &State, target: &str) -> Result<()> {
        use crate::internet::assistance_code;
        let source = self.principal()?;
        ensure!(source.permissions.connect, "connection_denied");
        let requester = assistance_code::short_id(&source.device).context("invalid_device")?;
        let target = assistance_code::target(target).context("invalid_device")?;
        ensure!(target != requester, "connection_denied");
        self.service.attempt(format!("notice:{}", source.device), 4)?;
        let mut rooms = state.rooms.lock().unwrap();
        let Some(device) = assistance_code::resolve_short(&target, rooms.hosts.keys().map(String::as_str))
            .map(str::to_owned) else { return Ok(()) };
        let Some(host) = rooms.hosts.get_mut(&device) else { return Ok(()) };
        let now = Instant::now();
        if host.assist.can_notify(now) && host.account.verify().is_ok()
            && host.tx.try_send(super::Event::AssistanceNotice { requester }).is_ok()
        {
            host.assist.next_notice = Some(now + Duration::from_secs(30));
        }
        Ok(())
    }

    pub(super) fn assist(&self, state: &State, issue: Option<AssistanceLifetime>) -> Result<super::Event> {
        let binding=self;
        binding.verify()?;
        let mut rooms = state.rooms.lock().unwrap();
        let host = rooms
            .hosts
            .get_mut(&binding.device)
            .context("device_offline")?;
        host.account.verify()?;
        host.assist.status(issue, &binding.device, Instant::now())
    }

    // The server never sees the password. Count reservations at both ends.
    pub(super) fn assistance_attempt(&self, target: &str) -> Result<()> {
        self.service.attempt(format!("assist-target:{target}"), 8)
    }


    pub(super) fn link_host(&self, login:&super::browser::Login,instance:uuid::Uuid,media_host:String)->Result<Option<super::browser::Host>> {
        ensure!(super::super::account_client::valid_device(&media_host),"invalid media identity");
        if self.service.origins.is_empty(){return Ok(None);}
        let grants=crate::internet::browser_grants::BrowserGrants::new(&login.service,self.service.store.clone())?;
        let owner=grants.owner_instance(&self.token,login.card.clone(),instance)?;
        Ok(Some(super::browser::Host{grants,owner,origin:login.service.clone(),media_host,invite:None}))
    }
    pub(super) fn allows_origin(&self,origin:&str)->bool{self.service.origins.contains(origin)}

    fn principal(&self) -> Result<Principal> {
        let principal = self.service.store.authenticate(&self.token)?;
        ensure!(principal.device == self.device, "unauthorized");
        Ok(principal)
    }

    fn current(&self, snapshot: &AccessSnapshot) -> Option<Principal> {
        snapshot
            .authenticate(&self.token)
            .ok()
            .filter(|who| who.device == self.device)
    }

    pub(super) fn verify(&self) -> Result<()> {
        ensure!(self.principal()?.permissions.host, "hosting_denied");
        Ok(())
    }

    pub(super) fn targets(&self) -> Result<Vec<String>> {
        self.service.store.authorized_targets(&self.token)
    }

    pub(super) fn authorize_registration(&self, request: &Request, assisted: bool) -> Result<()> {
        let snapshot = self.service.store.access_snapshot()?;
        let who = self.current(&snapshot).context("unauthorized")?;
        match request {
            Request::Host { device, .. } => ensure!(
                who.permissions.host && device == &who.device,
                "hosting_denied"
            ),
            Request::Join { device, .. } => {
                ensure!(
                    who.permissions.connect && device != &who.device,
                    "connection_denied"
                );
                if assisted {
                    self.service.attempt(format!("assist:{}", who.device), 10)?;
                } else {
                    ensure!(snapshot.allowed(&who.device, device), "connection_denied");
                }
            }
            _ => anyhow::bail!("registration_required"),
        }
        Ok(())
    }

    pub(super) fn check_member(&self, member: &Membership, assisted: bool) -> Result<()> {
        let snapshot = self.service.store.access_snapshot()?;
        let who = self.current(&snapshot).context("unauthorized")?;
        match member {
            Membership::Host { device, .. } => ensure!(
                who.permissions.host && device == &who.device,
                "hosting_denied"
            ),
            Membership::Viewer { device, .. } => ensure!(
                who.permissions.connect && (assisted || snapshot.allowed(&who.device, device)),
                "connection_denied"
            ),
        }
        Ok(())
    }
}

use super::super::account_client::AssistanceLifetime;

/// Only a random challenge travels over signaling. The two host processes
/// independently derive the password and the peers verify it over DTLS.
pub(super) struct Assist {
    pub(super) enabled: bool,
    challenge: Option<uuid::Uuid>,
    session: Option<String>,
    lifetime: AssistanceLifetime,
    deadline: Option<Instant>,
    next_notice: Option<Instant>,
}

impl Assist {
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled, challenge: None, session: None, lifetime: AssistanceLifetime::DEFAULT, deadline: None, next_notice: None }
    }

    fn can_notify(&self, now: Instant) -> bool {
        self.enabled && !self.busy() && self.next_notice.is_none_or(|at| now >= at)
    }

    fn issue(&mut self, mode: AssistanceLifetime, now: Instant) -> Result<()> {
        ensure!(!self.busy(), "assistance_busy");
        self.deadline = match mode {
            AssistanceLifetime::Once => None,
            AssistanceLifetime::Timed { seconds } => {
                ensure!((1..=3600).contains(&seconds), "invalid_assistance_lifetime");
                Some(now + Duration::from_secs(seconds.into()))
            }
        };
        self.lifetime = mode;
        self.challenge = Some(uuid::Uuid::new_v4());
        Ok(())
    }

    fn status(&mut self, issue: Option<AssistanceLifetime>, device: &str, now: Instant) -> Result<super::Event> {
        ensure!(self.enabled, "unsupported_version");
        if let Some(mode) = issue {
            self.issue(mode, now)?;
        } else if self.challenge.is_none() {
            self.issue(AssistanceLifetime::DEFAULT, now)?;
        }
        let remaining_seconds = self.deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(now);
            left.as_secs() as u32 + u32::from(left.subsec_nanos() != 0)
        });
        Ok(super::Event::AssistanceStatus {
            device: device.to_owned(),
            challenge: self.available(now).ok(),
            busy: self.busy(),
            lifetime: self.lifetime,
            remaining_seconds,
        })
    }

    pub(super) fn busy(&self) -> bool { self.session.is_some() }

    pub(super) fn available(&self, now: Instant) -> Result<uuid::Uuid> {
        ensure!(self.enabled && self.deadline.is_none_or(|d| now < d), "assistance_denied");
        ensure!(!self.busy(), "assistance_busy");
        self.challenge.context("assistance_denied")
    }

    pub(super) fn claim(&mut self, session: &str) {
        self.session = Some(session.to_owned());
    }

    pub(super) fn ended(&mut self, session: &str) {
        if self.session.as_deref() == Some(session) {
            self.session = None;
            if self.lifetime == AssistanceLifetime::Once {
                self.challenge = Some(uuid::Uuid::new_v4());
            }
        }
    }
}

#[cfg(test)]
mod assistance_tests {
    use super::*;

    #[test]
    fn timed_assistance_expires_without_rolling_the_deadline() {
        let now = Instant::now();
        let mut a = Assist::new(true);
        assert!(a.available(now).is_err());
        a.status(None, "device", now).unwrap();
        let challenge = a.available(now).unwrap();
        let expiry = now + Duration::from_secs(900);
        a.claim("current");
        assert!(a.available(now).is_err());
        assert!(a.status(Some(AssistanceLifetime::Once), "device", now).is_err());
        a.ended("current");
        assert_eq!(a.available(expiry - Duration::from_millis(1)).unwrap(), challenge);
        assert!(matches!(a.status(None, "device", expiry).unwrap(),
            super::super::Event::AssistanceStatus { challenge: None, remaining_seconds: Some(0), .. }));
        assert!(a.status(Some(AssistanceLifetime::Timed{seconds:3601}), "device", expiry).is_err());
        assert!(a.available(expiry).is_err());
        a.status(Some(AssistanceLifetime::DEFAULT), "device", expiry).unwrap();
        assert_ne!(a.available(expiry).unwrap(), challenge);
    }

    #[test]
    fn assistance_once_only_rotates_on_its_own_session_end() {
        let now = Instant::now();
        let mut a = Assist::new(true);
        a.status(Some(AssistanceLifetime::Once), "device", now).unwrap();
        let original = a.available(now).unwrap();
        a.claim("ours");
        a.ended("other");
        assert!(a.busy());
        a.ended("ours");
        assert_ne!(a.available(now).unwrap(), original);
        assert!(Assist::new(false).status(None, "device", now).is_err());
    }
}

impl Service {
    pub(super) fn new(path: PathBuf, origins:&[String]) -> Result<Self> {
        let store = Store::new(path);
        store.validate()?;
        ensure!(origins.len()<=64, "too many trusted web origins");
        let origins=origins.iter().map(|o|super::browser::https_origin(o)).collect::<Result<_>>()?;
        Ok(Self {
            store, origins,
            attempts: Mutex::default(),
            password_workers: Arc::new(Semaphore::new(4)),
        })
    }

    // Only failed or in-progress password operations cost a slot. A single source
    // cannot keep a bounded worker busy with guesses while the listener is idle.
    pub(super) fn attempt(&self, key: String, limit: u8) -> Result<()> {
        let mut entries = self.attempts.lock().unwrap();
        entries.retain(|_, (start, _)| start.elapsed() < Duration::from_secs(60));
        ensure!(
            entries.len() < 4096 || entries.contains_key(&key),
            "rate_limited"
        );
        let (_, count) = entries.entry(key).or_insert_with(|| (Instant::now(), 0));
        ensure!(*count < limit, "rate_limited");
        *count += 1;
        Ok(())
    }

    pub(super) fn succeeded(&self,key:&str){
        if let Some((_,count))=self.attempts.lock().unwrap().get_mut(key){*count=count.saturating_sub(1);}
    }
    pub(super) fn endpoint(self: &Arc<Self>, req: &HttpRequest) -> Option<Endpoint> {
        if req.uri().query().is_some(){return None;}
        let origins=req.headers().get_all("origin");
        if origins.iter().count()>1{return None;}
        let web=if let Some(h)=origins.iter().next(){
            let value=h.to_str().ok()?;
            if !self.origins.contains(value){return None;}
            Some(value.to_owned())
        }else{None};
        let header=req.headers().get("authorization");
        match req.uri().path(){
            "/v1/signal" if header.is_none()=>{
                let host=req.headers().get("host")?.to_str().ok()?;
                Some(Endpoint::Signal{origin:super::browser::service_origin(host).ok()?,web})
            }
            "/v1/account" if header.is_none()=>Some(Endpoint::Control(web.is_some())),
            _=>None,
        }
    }

    pub(super) fn bind(self:&Arc<Self>,token:&str)->Result<Binding>{
        ensure!(super::super::account_client::valid_device(token),"unauthorized");
        let principal=self.store.authenticate(token)?;
        Ok(Binding{service:self.clone(),token:Arc::new(token.to_owned().into()),device:principal.device})
    }

    // The successful control response is a publication boundary: an authorization
    // removed by this write must no longer own a route or relay allocation.
    fn reconcile(&self, state: &State) {
        let mut rooms = state.rooms.lock().unwrap();
        let snapshot = self.store.access_snapshot().ok();
        rooms.hosts.retain(|device, host| {
            if let Some(links)=&host.links {let _=links.grants.reconcile();}
            let can_host = snapshot
                .as_ref()
                .and_then(|s| host.account.current(s))
                .is_some_and(|p| p.permissions.host);
            let expired: Vec<_> = host
                .viewers
                .iter()
                .filter_map(|(session, viewer)| {
                    let granted = can_host
                        && snapshot.as_ref().is_some_and(|s| {
                            let assisted = host.assist.session.as_ref() == Some(session);
                            match &viewer.access {
                                super::ViewerAccess::Account(a)=>a.current(s).is_some_and(|p|p.permissions.connect && (assisted||s.allowed(&p.device,device))),
                                super::ViewerAccess::Link{view,..}=>view.active(),
                            }
                        });
                    (!granted).then(|| session.clone())
                })
                .collect();
            for session in expired {
                if let Some(viewer) = host.remove_session(&session) {
                    super::notify_ended(&host.tx, session.clone());
                    super::notify_ended(&viewer.tx, session);
                }
            }
            can_host
        });
    }

    async fn dispatch(
        self: &Arc<Self>,
        request: ControlRequest,
        nonce: String,
        source: IpAddr,
        state: &State,
        require_admin: bool,
    ) -> Result<ControlEvent> {
        let changes_policy = !matches!(
            &request,
            ControlRequest::Manage {
                action: Action::List,
                ..
            }
        );
        let key = format!("login:{source}");
        self.attempt(key.clone(), 30)?;
        let permit = self
            .password_workers
            .clone()
            .try_acquire_owned()
            .context("account_server_busy")?;
        let service = self.clone();
        let state = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let result = match request {
                ControlRequest::Manage {
                    email,
                    password,
                    action,
                } => {
                    let password = Zeroizing::new(password);
                    let result = if require_admin {
                        service.store.manage_admin(&email, &password, action)
                    } else {
                        service.store.manage(&email, &password, action)
                    };
                    result.map(|view| ControlEvent::Managed { view })
                }
                ControlRequest::Enroll {
                    email,
                    password,
                    card,
                    proof,
                    bearer,
                } => {
                    verify_enrollment(&nonce, &email, &card, &proof, &bearer)?;
                    service
                        .store
                        .enroll(&email, &password, &card.id(), &card.name, &bearer)
                        .map(|token| ControlEvent::Enrolled { token })
                }
                ControlRequest::Claim {
                    email,
                    card,
                    proof,
                    bearer,
                } => {
                    verify_enrollment(&nonce, &email, &card, &proof, &bearer)?;
                    service
                        .store
                        .claim(&email, &card.id(), &card.name, &bearer)
                        .map(|token| ControlEvent::Enrolled { token })
                }
            };
            // A requester may close the socket while a durable update is running.
            // Reconcile here so cancelling its response cannot skip the revocation.
            if result.is_ok() && changes_policy {
                service.reconcile(&state);
            }
            result
        })
        .await?;
        if result.is_ok() {
            if let Some((_, count)) = self.attempts.lock().unwrap().get_mut(&key) {
                *count = count.saturating_sub(1);
            }
        }
        result
    }

    pub(super) async fn web_manage(
        self: &Arc<Self>, request: ControlRequest, source: IpAddr, state: &State,
    ) -> Result<ControlEvent> {
        ensure!(matches!(request, ControlRequest::Manage { .. }), "invalid_account_request");
        self.dispatch(request, String::new(), source, state, true).await
    }

    pub(super) async fn control<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        self: &Arc<Self>,
        mut ws: WebSocketStream<S>,
        state: State,
        source: IpAddr,
        web: bool,
    ) -> Result<()> {
        let mut random = [0; 32];
        OsRng.fill_bytes(&mut random);
        let nonce = hex::encode(random);
        let reply = async {
            ws.send(Message::Text(serde_json::to_string(
                &ControlEvent::Challenge {
                    nonce: nonce.clone(),
                },
            )?))
            .await?;
            let message = ws.next().await.context("closed before account request")??;
            let text = message.to_text()?;
            ensure!(text.len() <= 16 * 1024, "account_request_too_large");
            let request = serde_json::from_str(text)
                .map_err(|_| anyhow::anyhow!("invalid_account_request"))?;
            ensure!(!web || matches!(&request,ControlRequest::Enroll{..}|ControlRequest::Claim{..}),"browser_viewer_required");
            let event = self
                .dispatch(request, nonce, source, &state, false)
                .await
                .unwrap_or_else(|e| ControlEvent::Error {
                    code: public_error(&e),
                });
            ws.send(Message::Text(serde_json::to_string(&event)?))
                .await?;
            ws.close(None).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(15), reply).await?
    }
}

pub(super) fn public_error(error: &anyhow::Error) -> String {
    // The store supplies fixed validation codes. Never echo paths or input from lower-level I/O errors.
    let text = error.to_string();
    if text.len() <= 80 && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        text
    } else {
        "account_request_denied".into()
    }
}

fn verify_enrollment(
    nonce: &str,
    email: &str,
    card: &PublicDevice,
    proof: &str,
    bearer: &str,
) -> Result<()> {
    ensure!(
        bearer.len() == 64
            && bearer
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid_bearer"
    );
    card.verify(&enrollment_proof_message(nonce, email, card, bearer), proof)
        .map_err(|_| anyhow::anyhow!("invalid_enrollment_proof"))
}
