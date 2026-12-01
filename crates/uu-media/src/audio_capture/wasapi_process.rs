//! Windows application-loopback capture, independent of a render endpoint's
//! final volume/mute stage. COM interfaces remain on the audio worker.
use anyhow::{ensure, Context, Result};
use std::{mem::ManuallyDrop, sync::mpsc, time::Duration};
use windows::{
    core::{implement, IUnknown, Interface, Ref, HRESULT},
    Win32::{
        Media::Audio::{
            ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
            IActivateAudioInterfaceCompletionHandler,
            IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
            AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVE_FORMAT_PCM,
        },
        System::{
            Com::{
                CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl,
                StructuredStorage::{
                    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                },
                BLOB, COINIT_MULTITHREADED,
            },
            Variant::VT_BLOB,
        },
    },
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// Completion can arrive on a different MTA thread. Only send a completion
// notification; retrieve the resulting COM interface on its owning worker.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Completion(mpsc::SyncSender<()>);
impl IAgileObject_Impl for Completion_Impl {}
impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

pub(super) struct Capture {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    _apartment: Apartment,
}
impl Capture {
    pub(super) fn system() -> Result<Self> {
        ensure!(
            platform_supported(),
            "Windows process-loopback requires an active physical console"
        );
        // Capture system render streams, not the microphone. In particular,
        // omit our own process tree so nested viewing cannot feed back here.
        Self::open(
            std::process::id(),
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        )
    }

    fn open(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let apartment = Apartment;
            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: mode,
                    },
                },
            };
            // The activation API reads this borrowed parameter blob. It is
            // not a PROPVARIANT-owned allocation and must not be cleared.
            let variant = ManuallyDrop::new(PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: std::mem::size_of_val(&params) as u32,
                                pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                                    .cast(),
                            },
                        },
                    }),
                },
            });
            let (send, wait) = mpsc::sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Completion(send).into();
            let activation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*variant),
                &handler,
            )
            .context("Windows process loopback activation")?;
            wait.recv_timeout(Duration::from_secs(3))
                .context("Windows process loopback activation timed out")?;
            let mut status = HRESULT(0);
            let mut result: Option<IUnknown> = None;
            activation.GetActivateResult(&mut status, &mut result)?;
            status.ok()?;
            let client: IAudioClient = result
                .context("missing process-loopback interface")?
                .cast()?;
            // Process loopback is a virtual render capture, not a hardware
            // endpoint. Request a concrete stereo PCM format and let the
            // shared audio engine perform sample-rate/format conversion.
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 192_000,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000,
                    0,
                    &format,
                    None,
                )
                .context("initialize Windows process-loopback PCM")?;
            let capture = client.GetService::<IAudioCaptureClient>()?;
            client.Start()?;
            Ok(Self {
                capture,
                client,
                _apartment: apartment,
            })
        }
    }

    pub(super) fn poll(&mut self) -> Result<Vec<Vec<f32>>> {
        let mut blocks = Vec::new();
        unsafe {
            for _ in 0..8 {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let mut bytes = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                self.capture
                    .GetBuffer(&mut bytes, &mut frames, &mut flags, None, None)?;
                let valid = frames <= 9600;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let data = if valid && (silent || !bytes.is_null()) {
                    if silent {
                        Some(vec![0.0; frames as usize * 2])
                    } else {
                        Some(
                            std::slice::from_raw_parts(bytes, frames as usize * 4)
                                .chunks_exact(2)
                                .map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0)
                                .collect(),
                        )
                    }
                } else {
                    None
                };
                // A successfully obtained WASAPI packet must always be
                // released, including on validation failures.
                self.capture.ReleaseBuffer(frames)?;
                blocks.push(data.context("invalid process-loopback PCM packet")?);
            }
        }
        Ok(blocks)
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{
        traits::{DeviceTrait, HostTrait, StreamTrait},
        FromSample, SizedSample,
    };
    use std::time::Instant;
    use windows::Win32::Media::Audio::PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
    fn tone<T: SizedSample + FromSample<f32>>(
        device: &cpal::Device,
        c: &cpal::StreamConfig,
    ) -> Result<cpal::Stream> {
        let mut index = 0u64;
        let rate = c.sample_rate.0 as f64;
        let channels = c.channels as usize;
        Ok(device.build_output_stream(
            c,
            move |output: &mut [T], _| {
                for frame in output.chunks_exact_mut(channels) {
                    let value =
                        (index as f64 * 440.0 * std::f64::consts::TAU / rate).sin() as f32 * 0.035;
                    let sample = T::from_sample(value);
                    frame.fill(sample);
                    index += 1;
                }
            },
            |_| {},
            None,
        )?)
    }
    #[derive(Debug)]
    struct Signal {
        rms: f32,
        tone_ratio: f32,
    }
    fn signal(capture: &mut Capture) -> Result<Signal> {
        let start = Instant::now();
        let mut energy = 0.0f64;
        let mut count = 0usize;
        let mut mono = Vec::new();
        while start.elapsed() < Duration::from_millis(950) {
            for block in capture.poll()? {
                for value in block.chunks_exact(2).map(|frame| frame[0]) {
                    energy += value as f64 * value as f64;
                    count += 1;
                    mono.push(value);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        ensure!(count > 4800, "no process-loopback samples");
        let mut ratio = 0.0f64;
        for samples in mono.chunks_exact(4800) {
            let (cos, sin, power) =
                samples
                    .iter()
                    .enumerate()
                    .fold((0.0, 0.0, 0.0), |(c, s, e), (i, v)| {
                        let phase = i as f64 * 440.0 * std::f64::consts::TAU / 48000.0;
                        let value = *v as f64;
                        (
                            c + value * phase.cos(),
                            s + value * phase.sin(),
                            e + value * value,
                        )
                    });
            if power > 1e-6 {
                ratio = ratio.max(2.0 * (cos * cos + sin * sin) / (samples.len() as f64 * power));
            }
        }
        Ok(Signal {
            rms: (energy / count as f64).sqrt() as f32,
            tone_ratio: ratio as f32,
        })
    }
    /// Explicit interactive audio fixture, never run in ordinary unit tests.
    /// Only our generated process tone is captured. The endpoint mute lease
    /// restores the prior state on normal exit or panic.
    #[test]
    #[ignore = "requires explicit owned Windows console audio fixture"]
    fn generated_process_audio_survives_render_endpoint_mute() -> Result<()> {
        ensure!(
            std::env::var_os("ECLIPSE_AUDIO_FIXTURE").is_some(),
            "explicit audio fixture required"
        );
        println!("opening owned process-only loopback");
        let mut capture = Capture::open(
            std::process::id(),
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        )?;
        println!("process loopback opened");
        let device = cpal::default_host()
            .default_output_device()
            .context("no output device")?;
        let config = device.default_output_config()?;
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => tone::<f32>(&device, &config.config())?,
            cpal::SampleFormat::I16 => tone::<i16>(&device, &config.config())?,
            cpal::SampleFormat::U16 => tone::<u16>(&device, &config.config())?,
            _ => anyhow::bail!("unsupported fixture sample format"),
        };
        stream.play()?;
        let original = signal(&mut capture)?;
        println!("owned tone before mute: {original:?}");
        let _capture_route = CaptureLease::separated();
        let mut lease = SafeMute::acquire()?;
        ensure!(lease.active()?, "test render endpoint is not muted");
        let muted = signal(&mut capture)?;
        drop(lease);
        let restored = signal(&mut capture)?;
        println!(
            "fixture own-render signal original={original:?} muted={muted:?} restored={restored:?}"
        );
        ensure!(
            [original, muted, restored]
                .iter()
                .all(|s| s.rms > 0.006 && s.tone_ratio > 0.35),
            "render mute suppressed captured audio"
        );
        Ok(())
    }
    #[test]
    fn fallback_cannot_coexist_with_physical_mute() {
        let mut r = Routes::default();
        r.begin_separated();
        r.begin_mute().unwrap();
        assert!(r.begin_endpoint().is_err() && !r.can_mute());
        r.muted -= 1;
        r.begin_endpoint().unwrap();
        assert!(r.begin_mute().is_err());
        r.endpoint -= 1;
        r.begin_separated();
        assert!(r.can_mute());
    }
}

// All system-audio capture workers and all speaker-mute leases use this
// process-wide gate. A fallback endpoint loopback must never start while a
// physical mute is owned, and a mute must never silence such a capture.
#[derive(Default)]
struct Routes {
    separated: usize,
    endpoint: usize,
    muted: usize,
    failed: bool,
}
impl Routes {
    fn can_mute(&self) -> bool {
        self.endpoint == 0 && !self.failed
    }
    fn begin_separated(&mut self) {
        self.separated += 1;
        if self.endpoint == 0 {
            self.failed = false;
        }
    }
    fn begin_endpoint(&mut self) -> Result<()> {
        self.failed = true;
        ensure!(
            self.muted == 0,
            "waiting for unsafe speaker mute to be released"
        );
        self.endpoint += 1;
        Ok(())
    }
    fn begin_mute(&mut self) -> Result<()> {
        ensure!(
            self.can_mute(),
            "host audio cannot be captured separately from the speaker mute"
        );
        self.muted += 1;
        Ok(())
    }
}
static ROUTES: std::sync::Mutex<Routes> = std::sync::Mutex::new(Routes {
    separated: 0,
    endpoint: 0,
    muted: 0,
    failed: false,
});
pub(super) struct CaptureLease {
    separated: bool,
}
impl CaptureLease {
    pub(super) fn separated() -> Self {
        ROUTES.lock().unwrap().begin_separated();
        Self { separated: true }
    }
    pub(super) fn endpoint() -> Result<Self> {
        ROUTES.lock().unwrap().begin_endpoint()?;
        Ok(Self { separated: false })
    }
    pub(super) fn source_failed(&self) {
        if self.separated {
            ROUTES.lock().unwrap().failed = true;
        }
    }
}
impl Drop for CaptureLease {
    fn drop(&mut self) {
        let mut routes = ROUTES.lock().unwrap();
        if self.separated {
            routes.separated -= 1;
        } else {
            routes.endpoint -= 1;
        }
    }
}

// RtlGetVersion is used rather than application-manifest-dependent version
// reporting. Actual API activation is still mandatory before muting.
fn platform_supported() -> bool {
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSGetActiveConsoleSessionId,
    };
    static VERSION: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let supported = *VERSION.get_or_init(|| unsafe {
        #[repr(C)]
        struct Version {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            service_pack: [u16; 128],
        }
        #[link(name = "ntdll")]
        extern "system" {
            fn RtlGetVersion(info: *mut Version) -> i32;
        }
        let mut info: Version = std::mem::zeroed();
        info.size = std::mem::size_of::<Version>() as u32;
        RtlGetVersion(&mut info) == 0
            && (info.major > 10 || (info.major == 10 && info.build >= 20348))
    });
    if !supported {
        return false;
    }
    let mut session = 0;
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session).is_ok()
            && session != 0
            && WTSGetActiveConsoleSessionId() == session
    }
}
pub(super) fn supported() -> bool {
    platform_supported() && ROUTES.lock().unwrap().can_mute()
}

struct MutePermit;
impl Drop for MutePermit {
    fn drop(&mut self) {
        ROUTES.lock().unwrap().muted -= 1;
    }
}

/// Physical output suppression is only acquired after the separated capture
/// path is known to work. If it later fails, release the platform mute before
/// allowing an endpoint loopback to resume.
pub(super) struct SafeMute {
    guard: Option<super::wasapi_mute::Guard>,
    permit: Option<MutePermit>,
}
impl SafeMute {
    pub(super) fn acquire() -> Result<Self> {
        ensure!(supported(), "Windows process-loopback audio is unavailable");
        let has_capture = ROUTES.lock().unwrap().separated != 0;
        let _probe = if has_capture {
            None
        } else {
            Some(Capture::system()?)
        };
        ROUTES.lock().unwrap().begin_mute()?;
        let permit = MutePermit;
        let guard = super::wasapi_mute::Output::new()?.lease()?;
        Ok(Self {
            guard: Some(guard),
            permit: Some(permit),
        })
    }
    pub(super) fn active(&mut self) -> Result<bool> {
        if !supported() {
            // Restore output first; only then permit the fallback capture.
            self.guard.take();
            self.permit.take();
            return Ok(false);
        }
        match self.guard.as_mut() {
            Some(guard) => guard.active(),
            None => Ok(false),
        }
    }
}
