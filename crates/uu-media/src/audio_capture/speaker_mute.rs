//! An interactive mute request retains the same platform lease as muted system
//! capture. COM and the PulseAudio mainloop stay on their creating thread.
use anyhow::{ensure, Context, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub struct SpeakerMute {
    release: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
    active: Arc<AtomicBool>,
}
impl SpeakerMute {
    pub fn supported() -> bool {
        #[cfg(windows)]
        {
            super::wasapi_process::supported()
        }
        #[cfg(not(windows))]
        {
            cfg!(target_os = "linux")
        }
    }

    pub fn acquire() -> Result<Self> {
        #[cfg(not(any(windows, target_os = "linux")))]
        anyhow::bail!("host speaker mute is unavailable on this platform");

        #[cfg(any(windows, target_os = "linux"))]
        {
            let (ready, result) = mpsc::sync_channel(1);
            let (release, stop) = mpsc::channel();
            let active = Arc::new(AtomicBool::new(false));
            let observed = active.clone();
            let worker = thread::Builder::new()
                .name("host-speaker-mute".into())
                .spawn(move || {
                    #[cfg(windows)]
                    let guard = super::wasapi_process::SafeMute::acquire();
                    #[cfg(target_os = "linux")]
                    let guard = super::pulse_route::Guard::acquire(&AtomicBool::new(false));
                    let guard = guard.and_then(|mut guard| {
                        ensure!(guard.active()?, "default output is not muted");
                        Ok(guard)
                    });
                    let mut guard = match guard {
                        Ok(guard) => guard,
                        Err(e) => {
                            let _ = ready.send(Err(e));
                            return;
                        }
                    };
                    observed.store(true, Ordering::Release);
                    if ready.send(Ok(())).is_err() {
                        return;
                    }
                    while matches!(
                        stop.recv_timeout(Duration::from_millis(400)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        // A host-side output change always wins. Report observed
                        // state without muting a new default or undoing user input.
                        observed.store(guard.active().unwrap_or(false), Ordering::Release);
                    }
                    observed.store(false, Ordering::Release);
                })?;
            let status = result.recv().context("host speaker mute worker stopped");
            if let Err(error) = status.and_then(|r| r) {
                let _ = worker.join();
                return Err(error);
            }
            Ok(Self {
                release,
                worker: Some(worker),
                active,
            })
        }
    }

    /// Last observed state of the output held by this lease.
    pub fn active(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
            && self.active.load(Ordering::Acquire)
    }
}
impl Drop for SpeakerMute {
    fn drop(&mut self) {
        let _ = self.release.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{
        audio::{AudioControl, OpusReceiver},
        audio_capture::{CaptureSession, Source},
    };
    use std::process::Command;

    fn pactl(args: &[&str]) -> Result<String> {
        let output = Command::new("pactl").args(args).output()?;
        ensure!(output.status.success(), "fixture pactl failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
    fn check_tone(
        phase: &str,
        capture: &mut CaptureSession,
        decoder: &mut OpusReceiver,
    ) -> Result<()> {
        let control = AudioControl::default();
        let start = std::time::Instant::now();
        let mut packets = 0;
        let mut with_signal = 0;
        while start.elapsed() < Duration::from_secs(5) && with_signal < 35 {
            if let Some(packet) = capture.next_packet()? {
                let pcm = decoder.decode(packet.sample_index as u32, &packet.data, &control)?;
                packets += 1;
                if pcm.iter().any(|v| v.abs() > 0.01) {
                    with_signal += 1;
                }
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        println!("{phase}: {with_signal} decoded Opus packets with tone out of {packets}");
        ensure!(with_signal == 35, "missing fixture tone during {phase}");
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated PULSE_SERVER with eclipse_test_output and a generated playback tone"]
    fn live_mute_preserves_encoded_tone_and_releases_the_last_route() -> Result<()> {
        ensure!(
            std::env::var_os("PULSE_SERVER").is_some(),
            "set the isolated test server"
        );
        let original = pactl(&["get-default-sink"])?;
        ensure!(
            original == "eclipse_test_output",
            "expected the owned audio fixture"
        );
        let stop = AtomicBool::new(false);
        let mut capture = CaptureSession::new(Source::System, &stop)?;
        let mut decoder = OpusReceiver::new()?;
        check_tone("original", &mut capture, &mut decoder)?;

        let live = SpeakerMute::acquire()?;
        assert!(live.active());
        let silent = pactl(&["get-default-sink"])?;
        assert_ne!(silent, original);
        let sinks = pactl(&["list", "short", "sinks"])?;
        let index = sinks
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|row| row.get(1) == Some(&silent.as_str()))
            .context("owned silent sink missing")?[0]
            .to_string();
        let inputs = pactl(&["list", "short", "sink-inputs"])?;
        assert!(
            !inputs.is_empty()
                && inputs
                    .lines()
                    .all(|l| l.split_whitespace().nth(1) == Some(&index))
        );
        check_tone("muted", &mut capture, &mut decoder)?;

        let persistent = CaptureSession::new(Source::SystemMuted, &stop)?;
        let other = SpeakerMute::acquire()?;
        drop(live);
        assert!(other.active());
        drop(other);
        assert_eq!(pactl(&["get-default-sink"])?, silent);
        check_tone("persistent lease", &mut capture, &mut decoder)?;
        drop(persistent);
        assert_eq!(pactl(&["get-default-sink"])?, original);
        check_tone("restored", &mut capture, &mut decoder)?;
        assert!(!pactl(&["list", "short", "sinks"])?.contains(&silent));

        let manual = "eclipse_test_manually_selected";
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={manual}"),
        ])?;
        let live = SpeakerMute::acquire()?;
        pactl(&["set-default-sink", manual])?;
        let start = std::time::Instant::now();
        while live.active() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!live.active());
        drop(live);
        assert_eq!(pactl(&["get-default-sink"])?, manual);
        pactl(&["set-default-sink", &original])?;
        pactl(&["unload-module", &module])?;
        Ok(())
    }
}
