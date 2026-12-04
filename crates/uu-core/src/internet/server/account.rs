//! Authenticated account control and device-bound signaling on the TLS listener.
use super::{Endpoint, HttpRequest, Membership, Request, State};
use crate::{
    device_trust::PublicDevice,
    internet::accounts::{AccessSnapshot, Action, Principal, Store, View},
};
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rand::{distributions::Alphanumeric, rngs::OsRng, Rng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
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
    pub(super) fn assist(&self, state: &State, request: AssistanceRequest) -> Result<super::Event> {
        let binding=self;
        binding.verify()?;
        let mut rooms = state.rooms.lock().unwrap();
        let host = rooms
            .hosts
            .get_mut(&binding.device)
            .context("device_offline")?;
        host.account.verify()?;
        host.assist.status(request, &binding.device, Instant::now())
    }

    pub(super) fn assistance_verified(&self) {
        self.service.succeeded(&format!("assist:{}", self.device));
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

use super::super::{account_client::AssistanceLifetime, assistance_code};

pub(super) enum AssistanceRequest {
    Legacy { rotate: bool },
    Status { issue: Option<AssistanceLifetime>, compact: bool },
}

pub(super) struct Assist {
    password: Zeroizing<String>,
    session: Option<String>,
    lifetime: AssistanceLifetime,
    deadline: Option<Instant>,
    issued: bool,
    supports_compact: bool,
}

impl Assist {
    pub(super) fn new(supports_compact: bool) -> Self {
        Self {
            password: Self::password(false),
            session: None,
            lifetime: AssistanceLifetime::Once,
            deadline: None,
            issued: false,
            supports_compact,
        }
    }

    fn password(compact: bool) -> Zeroizing<String> {
        if compact { return assistance_code::routing_code().into(); }
        let code: String = OsRng
            .sample_iter(Alphanumeric)
            .take(12)
            .map(char::from)
            .collect();
        code.into()
    }

    fn issue(&mut self, mode: AssistanceLifetime, now: Instant, compact: bool) -> Result<()> {
        ensure!(!self.busy(), "assistance_busy");
        self.deadline = match mode {
            AssistanceLifetime::Once => None,
            AssistanceLifetime::Timed { seconds } => {
                ensure!((1..=3600).contains(&seconds), "invalid_assistance_lifetime");
                Some(now + Duration::from_secs(seconds.into()))
            }
        };
        self.lifetime = mode;
        self.password = Self::password(compact && self.supports_compact);
        self.issued = true;
        Ok(())
    }

    fn status(&mut self, request: AssistanceRequest, device: &str, now: Instant) -> Result<super::Event> {
        let legacy = matches!(request, AssistanceRequest::Legacy { .. });
        let compact = matches!(request, AssistanceRequest::Status { compact: true, .. });
        match request {
            AssistanceRequest::Legacy { rotate: true } => self.issue(AssistanceLifetime::Once, now, false)?,
            AssistanceRequest::Legacy { rotate: false } => self.issued = true,
            AssistanceRequest::Status { issue: Some(mode), .. } => self.issue(mode, now, compact)?,
            AssistanceRequest::Status { issue: None, .. } if !self.issued && !self.busy() => {
                self.issue(AssistanceLifetime::DEFAULT, now, compact)?;
            }
            AssistanceRequest::Status { issue: None, .. } => (),
        }
        let remaining_seconds = self.deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(now);
            left.as_secs() as u32 + u32::from(left.subsec_nanos() != 0)
        });
        let busy = self.busy();
        let readable = compact || !assistance_code::is_compact_code(&self.password);
        let password = (readable && !busy && remaining_seconds != Some(0)).then(|| self.password.to_string());
        let device = device.to_owned();
        Ok(if legacy {
            super::Event::Assistance { device, password, busy }
        } else {
            super::Event::AssistanceStatus { device, password, busy, lifetime: self.lifetime, remaining_seconds }
        })
    }

    pub(super) fn busy(&self) -> bool {
        self.session.is_some()
    }

    pub(super) fn verify(&self, presented: &str, now: Instant) -> Result<()> {
        ensure!(
            self.deadline.is_none_or(|deadline| now < deadline)
                && self.password.as_bytes().ct_eq(presented.as_bytes()).into(),
            "assistance_denied"
        );
        Ok(())
    }

    pub(super) fn claim(&mut self, session: &str) {
        self.session = Some(session.to_owned());
        self.issued = true;
    }

    pub(super) fn ended(&mut self, session: &str) {
        if self.session.as_deref() == Some(session) {
            self.session = None;
            if self.lifetime == AssistanceLifetime::Once {
                self.password = Self::password(assistance_code::is_compact_code(&self.password));
            }
        }
    }
}

#[cfg(test)]
mod assistance_tests {
    use super::*;

    fn status(issue: Option<AssistanceLifetime>) -> AssistanceRequest {
        AssistanceRequest::Status { issue, compact: false }
    }

    #[test]
    fn timed_assistance_reuses_password_until_original_deadline_without_rolling_it() {
        let start = Instant::now();
        let mut assist = Assist::new(false);
        let event = assist.status(status(None), "test-device", start).unwrap();
        let super::super::Event::AssistanceStatus { password: Some(password), lifetime, remaining_seconds, .. } = event else { panic!("no default timed password") };
        assert_eq!(lifetime, AssistanceLifetime::Timed { seconds: 900 });
        assert_eq!(remaining_seconds, Some(900));

        let earlier = start + Duration::from_secs(60);
        assist.verify(&password, earlier).unwrap();
        assist.claim("first");
        assert!(assist.busy());
        assert!(assist.status(status(Some(AssistanceLifetime::Once)), "test-device", earlier).is_err());
        assist.ended("unrelated");
        assert!(assist.busy());
        assist.ended("first");
        assert!(!assist.busy());
        assist.verify(&password, earlier).unwrap();
        assert!(matches!(assist.status(status(None), "test-device", earlier).unwrap(),
            super::super::Event::AssistanceStatus { remaining_seconds: Some(840), .. }));
        let expiry = start + Duration::from_secs(900);
        assert!(assist.verify(&password, expiry).is_err());
        assert!(matches!(assist.status(status(None), "test-device", expiry).unwrap(),
            super::super::Event::AssistanceStatus { remaining_seconds: Some(0), password: None, .. }));
        assert!(assist.status(status(Some(AssistanceLifetime::Timed { seconds: 3601 })), "test-device", expiry).is_err());
        assert!(assist.verify(&password, expiry).is_err());
        assert!(matches!(
            assist.status(status(Some(AssistanceLifetime::Timed { seconds: 3600 })), "test-device", expiry).unwrap(),
            super::super::Event::AssistanceStatus { remaining_seconds: Some(3600), password: Some(_), .. }
        ));
    }

    #[test]
    fn one_time_assistance_retires_only_on_its_own_end_and_legacy_stays_one_time() {
        let now = Instant::now();
        let mut assist = Assist::new(false);
        let event = assist.status(AssistanceRequest::Legacy { rotate: false }, "test-device", now).unwrap();
        let super::super::Event::Assistance { password: Some(password), .. } = event else { panic!("no legacy password") };
        assert!(matches!(assist.status(status(None), "test-device", now).unwrap(),
            super::super::Event::AssistanceStatus { lifetime: AssistanceLifetime::Once, .. }));
        assist.ended("unrelated");
        assist.verify(&password, now).unwrap();
        assist.claim("ours");
        assist.ended("ours");
        assert!(assist.verify(&password, now).is_err());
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
