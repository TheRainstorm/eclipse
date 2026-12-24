//! Blocking service management transport. The UI submits jobs and consumes
//! events; this owner holds the worker stop flag and bounded channels.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use uu_core::service_admin::{
    windows::{build_status, control_owner, request_owner, status, BuildStatus},
    PluginRequest, Request, Response, TrustRequest,
};
use windows_sys::Win32::System::Services::SERVICE_RUNNING;
use crate::connection_service_ui::endpoint::{Poll as EndpointPoll, PollResult};

fn endpoint_poll_result(result: &anyhow::Result<Response>) -> PollResult {
    match result {
        Ok(Response::Endpoints { .. }) => PollResult::Supported,
        Ok(Response::Error { message }) if message.contains("unknown variant `endpoints`")
            || message.contains("unsupported endpoint") => PollResult::Unsupported,
        Err(error) if error.chain().filter_map(|error|error.downcast_ref::<std::io::Error>()).any(|error|
            matches!(error.kind(),std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
            || matches!(error.raw_os_error(),Some(109 | 232))) => PollResult::Closed,
        _ => PollResult::Transient,
    }
}

/// The protected host owns its live verification choices. Only mirror a
/// confirmed response to matching locally saved account endpoints.
fn mirror_connection_verification(result: Result<Response, String>) -> Result<Response, String> {
    if let Ok(Response::Connections { snapshot }) = &result {
        let mirror = (|| -> anyhow::Result<()> {
            let config = uu_core::Config::from_env()?;
            let store = uu_core::device_book::Store::open(config.at("device-trust"))?;
            store.mirror_temporary_verifications(snapshot.entries.iter()
                .map(|entry| (entry.address.as_str(), entry.insecure_skip_verify)))?;
            Ok(())
        })();
        if let Err(error) = mirror {
            return Err(uu_i18n::format!("后台已确认，但本机临时证书校验选择同步失败：{error:#}"));
        }
    }
    result
}

pub(super) enum Job {
    Refresh,
    Start,
    Stop,
    HistoryRefresh,
    ChatSend { session: Option<String>, text: String },
    ChatClear,
    Rpc(Request),
    SaveWithBootstrap { config: uu_core::Config, save: uu_core::host_admin::Request },
}
impl Job {
    /// Background refresh has no completion event; locking the whole service
    /// form for it leaves stale busy state after a successful deployment.
    pub(super) fn foreground(&self) -> bool {
        !matches!(self, Self::Refresh | Self::HistoryRefresh | Self::ChatSend { .. } | Self::ChatClear)
    }
}
pub(super) enum Event {
    State {
        state: u32,
        build: Option<BuildStatus>,
        response: Result<Response, String>,
    },
    Done(Result<Response, String>),
    History(Result<Response, String>),
    Endpoints { owner: Option<(u32, Option<String>)>, result: Result<Response, String> },
    Trust {
        completed: bool,
        result: Result<Response, String>,
    },
    Connections {
        completed: bool,
        result: Result<Response, String>,
    },
    Plugins {
        completed: bool,
        result: Result<Response, String>,
    },
    SessionControls(Result<Response, String>),
    Chat(Result<Response, String>),
}

pub(super) struct Worker {
    pub sender: mpsc::SyncSender<Job>,
    pub events: mpsc::Receiver<Event>,
    stop: Arc<AtomicBool>,
}
impl Worker {
    pub(super) fn start() -> Self {
        let (sender, jobs) = mpsc::sync_channel(8);
        let (send, events) = mpsc::sync_channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = send.send(Event::Done(Err(e.to_string())));
                    return;
                }
            };
            let mut trust_at = Instant::now();
            let mut plugins_at = Instant::now();
            let mut history_at = Instant::now();
            let mut history_revision = None;
            let mut endpoint_poll = EndpointPoll::new(Instant::now());
            let mut legacy_center = None;
            let mut chat_after_id: u64 = 0;
            let mut chat_unsupported_owner: Option<(u32, Option<String>)> = None;
            let mut has_active_sessions = false;
            while !stopped.load(Ordering::Acquire) {
                let wait = if has_active_sessions {
                    Duration::from_millis(350)
                } else {
                    Duration::from_millis(750)
                };
                match jobs.recv_timeout(wait) {
                    Ok(Job::Refresh) => {}
                    Ok(Job::HistoryRefresh) => { history_at = Instant::now(); history_revision = None; }
                    Ok(Job::ChatSend { session, text }) => {
                        let result = runtime
                            .block_on(request_owner(Request::Admin {
                                request: uu_core::host_admin::Request::ChatSend { session, text },
                            }))
                            .map_err(|e| format!("{e:#}"));
                        if let Ok(Response::Admin {
                            response: uu_core::host_admin::Response::ChatSent { ref message },
                        }) = result
                        {
                            chat_after_id = chat_after_id.max(message.id);
                        }
                        let _ = send.send(Event::Chat(result));
                    }
                    Ok(Job::ChatClear) => {
                        let result = runtime
                            .block_on(request_owner(Request::Admin {
                                request: uu_core::host_admin::Request::ChatClear,
                            }))
                            .map_err(|e| format!("{e:#}"));
                        chat_after_id = 0;
                        let _ = send.send(Event::Chat(result));
                    }
                    Ok(job @ (Job::Start | Job::Stop)) => {
                        let result = control_owner(matches!(job, Job::Start))
                            .map(|_| Response::Applied)
                            .map_err(|e| format!("{e:#}"));
                        let _ = send.send(Event::Done(result));
                    }
                    Ok(Job::SaveWithBootstrap { config, save }) => {
                        let result = runtime.block_on(crate::connection_service_ui::community::save_with_bootstrap(
                            &config, save, request_owner,
                        )).map_err(|error| format!("{error:#}"));
                        let _ = send.send(Event::Done(result));
                    }
                    Ok(Job::Rpc(request)) => {
                        let trust = matches!(request, Request::Trust { .. });
                        let connections = matches!(request, Request::Connections { .. });
                        let plugins = matches!(request, Request::Plugins { .. });
                        let result = runtime
                            .block_on(request_owner(request))
                            .map_err(|e| format!("{e:#}"));
                        let result = if connections { mirror_connection_verification(result) } else { result };
                        let _ = send.send(if trust {
                            Event::Trust {
                                completed: true,
                                result,
                            }
                        } else if connections {
                            Event::Connections {
                                completed: true,
                                result,
                            }
                        } else if plugins {
                            Event::Plugins {
                                completed: true,
                                result,
                            }
                        } else {
                            Event::Done(result)
                        });
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let build = build_status().ok();
                let state = build
                    .as_ref()
                    .map(|b| b.state)
                    .unwrap_or_else(|| match status() {
                        Ok(state) => state,
                        Err(error)
                            if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                e.raw_os_error()
                                    == Some(
                                        windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST
                                            as i32,
                                    )
                            }) =>
                        {
                            0
                        }
                        Err(_) => u32::MAX,
                    });
                let endpoint_owner=build.as_ref().map(|build|(build.process_id,build.profile.clone()));
                endpoint_poll.observe(endpoint_owner.clone(),build.as_ref().and_then(|build|build.running.as_ref()).map(|version|version.revision.clone()),state==SERVICE_RUNNING,Instant::now());
                let response = if state == SERVICE_RUNNING {
                    runtime
                        .block_on(request_owner(Request::Status))
                        .map_err(|e| format!("{e:#}"))
                } else {
                    Err(uu_i18n::text("后台服务未启动；启动服务后读取和修改同一份配置。").into())
                };
                if send
                    .send(Event::State {
                        state,
                        build,
                        response,
                    })
                    .is_err()
                {
                    break;
                }
                if endpoint_poll.due(Instant::now()) {
                    let endpoints = runtime.block_on(request_owner(Request::Endpoints));
                    endpoint_poll.completed(endpoint_poll_result(&endpoints),Instant::now());
                    let endpoints=endpoints.map_err(|error|format!("{error:#}"));
                    if send.send(Event::Endpoints {owner:endpoint_owner.clone(),result:endpoints}).is_err() { break; }
                }
                if state == SERVICE_RUNNING {
                    use uu_core::host_admin::Request as Admin;
                    let inspect = |request| runtime.block_on(request_owner(Request::Admin { request }));
                    let owner = endpoint_owner.clone();
                    let result = if owner.is_some() && owner == legacy_center {
                        inspect(Admin::SessionCenter)
                    } else {
                        // Older services reject the new read-only request. Cache
                        // only a successful legacy read for that running owner.
                        inspect(Admin::SessionCenterWithPointers).or_else(|_| {
                            let center = inspect(Admin::SessionCenter)?;
                            legacy_center = owner.clone();
                            Ok::<_, anyhow::Error>(center)
                        })
                    }.map_err(|e| format!("{e:#}"));
                    has_active_sessions = matches!(
                        &result,
                        Ok(Response::Admin {
                            response: uu_core::host_admin::Response::SessionCenter { center }
                        }) if !center.sessions.is_empty()
                    );
                    if send.send(Event::SessionControls(result)).is_err() {
                        break;
                    }
                    if owner.is_none() || owner != chat_unsupported_owner {
                        let chat_res = inspect(Admin::ChatPoll { after_id: chat_after_id })
                            .map_err(|e| format!("{e:#}"));
                        match &chat_res {
                            Ok(Response::Admin {
                                response: uu_core::host_admin::Response::ChatMessages { latest_id, .. },
                            }) => {
                                chat_after_id = chat_after_id.max(*latest_id);
                                if send.send(Event::Chat(chat_res)).is_err() {
                                    break;
                                }
                            }
                            Ok(Response::Error { message })
                                if message.contains("unknown variant") =>
                            {
                                chat_unsupported_owner = owner;
                            }
                            _ => {}
                        }
                    }

                } else {
                    has_active_sessions = false;
                    chat_after_id = 0;
                }
                if state == SERVICE_RUNNING && Instant::now() >= trust_at {
                    let result = runtime
                        .block_on(request_owner(Request::Trust {
                            request: TrustRequest::Inspect,
                        }))
                        .map_err(|e| format!("{e:#}"));
                    if send
                        .send(Event::Trust {
                            completed: false,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                    trust_at = Instant::now() + Duration::from_secs(5);
                    let result = runtime
                        .block_on(request_owner(Request::Connections {
                            request: uu_core::service_admin::connections::Request::Inspect,
                        }))
                        .map_err(|e| format!("{e:#}"));
                    let result = mirror_connection_verification(result);
                    if send
                        .send(Event::Connections {
                            completed: false,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                if state == SERVICE_RUNNING && Instant::now() >= plugins_at {
                    let result = runtime
                        .block_on(request_owner(Request::Plugins {
                            request: PluginRequest::Inspect,
                        }))
                        .map_err(|e| format!("{e:#}"));
                    if send
                        .send(Event::Plugins {
                            completed: false,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                    plugins_at = Instant::now() + Duration::from_secs(5);
                }
                if Instant::now() >= history_at {
                    let result = if state == SERVICE_RUNNING {
                        runtime.block_on(request_owner(Request::ConnectionHistory { revision: history_revision }))
                            .map_err(|error| format!("{error:#}"))
                    } else {
                        history_revision = None;
                        uu_core::Config::from_env().map_err(|error| error.to_string()).and_then(|config|
                            uu_core::connection_history::History::read(&config.at("server/device-trust/connection-history.json"))
                                .map(|snapshot| Response::ConnectionHistory { snapshot: Some(snapshot.inactive()) })
                                .map_err(|error| format!("{error:#}")))
                    };
                    if let Ok(Response::ConnectionHistory { snapshot: Some(snapshot) }) = &result {
                        history_revision = Some(snapshot.revision);
                    }
                    if send.send(Event::History(result)).is_err() { break; }
                    history_at = Instant::now() + Duration::from_secs(5);
                }
            }
        });

        Self {
            sender,
            events,
            stop,
        }
    }
    #[cfg(test)]
    pub(super) fn from_channels(
        sender: mpsc::SyncSender<Job>,
        events: mpsc::Receiver<Event>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            sender,
            events,
            stop,
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
