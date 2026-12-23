//! Background port-forwarding daemon: automatically establishes and maintains
//! headless encrypted tunnels for all paired devices with `auto_start` rules
//! as soon as Eclipse starts, without opening a video streaming window.
use super::{Client, ForwardRule, RuleStatus};
use crate::{
    device_book::{Destination, Store},
    Config,
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{watch, Notify};

const BACKOFF_SECS: &[u64] = &[3, 6, 12, 20, 30];

static ACTIVE_DEVICES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn active_registry() -> &'static Mutex<HashSet<String>> {
    ACTIVE_DEVICES.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Returns true when this process's background daemon is currently managing
/// auto-start port-forwarding rules for `device_id`.
pub(crate) fn is_device_active(device_id: &str) -> bool {
    active_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(device_id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelState {
    Connecting,
    Connected,
    Waiting { message: String, retry_in_secs: u64 },
}

#[derive(Clone, Debug)]
pub struct DeviceTunnelStatus {
    pub state: TunnelState,
    pub rules: Vec<RuleStatus>,
}

struct WorkerState {
    state: TunnelState,
    retry_at: Option<Instant>,
    rules: Vec<ForwardRule>,
    client: Arc<Client>,
}

struct Worker {
    stop: watch::Sender<bool>,
    wake: Arc<Notify>,
    shared: Arc<Mutex<WorkerState>>,
}

impl Worker {
    fn stop_now(&self) {
        self.stop.send_replace(true);
        self.wake.notify_waiters();
        self.shared.lock().unwrap().client.stop();
    }
}

pub struct Manager {
    config: Config,
    runtime: Option<tokio::runtime::Runtime>,
    workers: Arc<Mutex<HashMap<String, Worker>>>,
}

impl Manager {
    pub fn start(config: Config) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("eclipse-portfwd")
            .enable_all()
            .build()?;
        Ok(Self {
            config,
            runtime: Some(runtime),
            workers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Reconcile background workers against saved device profiles and their `auto_start` rules.
    pub fn sync(&self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let Ok(store) = Store::open(self.config.at("device-trust")) else {
            return;
        };
        let Ok(book) = store.read() else {
            return;
        };

        let mut desired: HashMap<String, Vec<ForwardRule>> = HashMap::new();
        for profile in &book.devices {
            if profile.peer.is_none() {
                continue;
            }
            let supported = profile.route().is_ok_and(|route| {
                !matches!(
                    route.destination,
                    Destination::Assistance { .. }
                        | Destination::LegacyInternet { .. }
                        | Destination::Unavailable(_)
                )
            });
            if !supported {
                continue;
            }
            let auto_rules: Vec<ForwardRule> = profile
                .forward_rules
                .iter()
                .filter(|r| r.auto_start && r.validate().is_ok())
                .cloned()
                .collect();
            if !auto_rules.is_empty() {
                desired.insert(profile.id.clone(), auto_rules);
            }
        }

        let mut workers = self.workers.lock().unwrap();
        let mut registry = active_registry().lock().unwrap_or_else(|e| e.into_inner());

        // Stop workers whose devices no longer have auto_start rules.
        let remove_ids: Vec<String> = workers
            .keys()
            .filter(|id| !desired.contains_key(*id))
            .cloned()
            .collect();
        for id in remove_ids {
            if let Some(worker) = workers.remove(&id) {
                worker.stop_now();
            }
            registry.remove(&id);
        }

        // Start or update workers for each desired device.
        for (device_id, rules) in desired {
            registry.insert(device_id.clone());
            if let Some(worker) = workers.get(&device_id) {
                let mut st = worker.shared.lock().unwrap();
                if st.rules != rules {
                    let old_ids: HashSet<String> = st.rules.iter().map(|r| r.id.clone()).collect();
                    let new_ids: HashSet<String> = rules.iter().map(|r| r.id.clone()).collect();
                    for removed in old_ids.difference(&new_ids) {
                        st.client.stop_rule(removed);
                    }
                    for rule in &rules {
                        if !st.client.is_rule_running(&rule.id) {
                            let _ = st.client.start_rule(rule.clone());
                        }
                    }
                    st.rules = rules;
                }
                continue;
            }

            let client = Arc::new(Client::new());
            client.set_auto_start_rules(rules.clone());
            let shared = Arc::new(Mutex::new(WorkerState {
                state: TunnelState::Connecting,
                retry_at: None,
                rules,
                client,
            }));
            let (stop_tx, stop_rx) = watch::channel(false);
            let wake = Arc::new(Notify::new());
            let worker_config = self.config.clone();
            let worker_device = device_id.clone();
            let worker_shared = shared.clone();
            let worker_wake = wake.clone();
            runtime.spawn(run_device_loop(
                worker_device,
                worker_config,
                worker_shared,
                stop_rx,
                worker_wake,
            ));
            workers.insert(
                device_id,
                Worker {
                    stop: stop_tx,
                    wake,
                    shared,
                },
            );
        }
    }

    pub fn reconnect(&self, device_id: &str) {
        if let Some(worker) = self.workers.lock().unwrap().get(device_id) {
            worker.wake.notify_waiters();
        }
    }

    pub fn status(&self, device_id: &str) -> Option<DeviceTunnelStatus> {
        let workers = self.workers.lock().unwrap();
        let worker = workers.get(device_id)?;
        let st = worker.shared.lock().unwrap();
        let state = match &st.state {
            TunnelState::Waiting { message, .. } => {
                let retry_in_secs = st
                    .retry_at
                    .map(|at| at.saturating_duration_since(Instant::now()).as_secs())
                    .unwrap_or(0);
                TunnelState::Waiting {
                    message: message.clone(),
                    retry_in_secs,
                }
            }
            other => other.clone(),
        };
        let rules = st.client.snapshots();
        Some(DeviceTunnelStatus { state, rules })
    }

    pub fn active_summary(&self) -> (usize, usize) {
        let workers = self.workers.lock().unwrap();
        let mut connected_devices = 0usize;
        let mut active_rules = 0usize;
        for worker in workers.values() {
            let st = worker.shared.lock().unwrap();
            if matches!(st.state, TunnelState::Connected) {
                connected_devices += 1;
                active_rules += st
                    .client
                    .snapshots()
                    .into_iter()
                    .filter(|r| r.active)
                    .count();
            }
        }
        (connected_devices, active_rules)
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let mut workers = self.workers.lock().unwrap();
        let mut registry = active_registry().lock().unwrap_or_else(|e| e.into_inner());
        for (id, worker) in workers.drain() {
            worker.stop_now();
            registry.remove(&id);
        }
        drop(registry);
        drop(workers);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(400));
        }
    }
}

async fn run_device_loop(
    device_id: String,
    config: Config,
    shared: Arc<Mutex<WorkerState>>,
    mut stop: watch::Receiver<bool>,
    wake: Arc<Notify>,
) {
    let mut attempt = 0usize;
    loop {
        if *stop.borrow() {
            break;
        }
        let client = {
            let mut st = shared.lock().unwrap();
            let fresh = Arc::new(Client::new());
            fresh.set_auto_start_rules(st.rules.clone());
            st.client = fresh.clone();
            st.state = TunnelState::Connecting;
            st.retry_at = None;
            fresh
        };

        // Monitor client.available() to promote Connecting -> Connected promptly.
        let (monitor_stop_tx, mut monitor_stop_rx) = watch::channel(false);
        let mon_client = client.clone();
        let mon_shared = shared.clone();
        let monitor = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(150));
            loop {
                tokio::select! {
                    _ = monitor_stop_rx.changed() => break,
                    _ = tick.tick() => {
                        if mon_client.available() {
                            let mut st = mon_shared.lock().unwrap();
                            if matches!(st.state, TunnelState::Connecting) {
                                st.state = TunnelState::Connected;
                            }
                            break;
                        }
                    }
                }
            }
        });

        let connected_before = Instant::now();
        let result = crate::device_profile::run_port_forward_tunnel(
            &device_id,
            config.clone(),
            client.clone(),
            stop.clone(),
        )
        .await;
        monitor_stop_tx.send_replace(true);
        monitor.abort();
        client.stop();

        if *stop.borrow() {
            break;
        }

        let was_connected = matches!(shared.lock().unwrap().state, TunnelState::Connected)
            || connected_before.elapsed() > Duration::from_secs(10);
        if was_connected {
            attempt = 0;
        }
        let delay_secs = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
        attempt = attempt.saturating_add(1);
        let message = match result {
            Ok(()) => uu_i18n::text("连接已断开，等待自动重连").to_owned(),
            Err(err) => err.to_string(),
        };
        {
            let mut st = shared.lock().unwrap();
            st.state = TunnelState::Waiting {
                message,
                retry_in_secs: delay_secs,
            };
            st.retry_at = Some(Instant::now() + Duration::from_secs(delay_secs));
        }

        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            _ = wake.notified() => {
                attempt = 0;
            }
            _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
        }
    }
}
