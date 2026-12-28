//! Microphone capture with cpal. The device is opened for each recording and closed afterwards, so a
//! headset that was plugged in or a new default device is picked up without restarting. It also keeps
//! the mic (and the OS "microphone in use" indicator) off between dictations.
//!
//! Audio is captured in the device's native format, mixed to mono and resampled to 16 kHz int16.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};

use crate::audio::{SAMPLE_RATE, f32_to_i16, resample};
use crate::config::DeviceSetting;

pub fn list_input_devices() -> Vec<String> {
    cpal::default_host()
        .input_devices()
        .map(|devices| devices.map(|d| d.to_string()).collect())
        .unwrap_or_default()
}

pub fn list_output_devices() -> Vec<String> {
    cpal::default_host()
        .output_devices()
        .map(|devices| devices.map(|d| d.to_string()).collect())
        .unwrap_or_default()
}

fn default_input() -> Result<cpal::Device> {
    cpal::default_host()
        .default_input_device()
        .ok_or_else(|| anyhow!("no input device available"))
}

/// "default" / "" -> system default; a number -> that index; otherwise the first name containing the string.
pub fn resolve_device(setting: &DeviceSetting) -> Result<cpal::Device> {
    match setting {
        DeviceSetting::Index(i) if *i < 0 => default_input(),
        DeviceSetting::Index(i) => cpal::default_host()
            .input_devices()?
            .nth(*i as usize)
            .ok_or_else(|| anyhow!("no input device with index {i} (see `wisprcheap devices`)")),
        DeviceSetting::Name(name)
            if name.trim().is_empty() || name.eq_ignore_ascii_case("default") =>
        {
            default_input()
        }
        DeviceSetting::Name(name) => {
            let needle = name.to_lowercase();
            let devices: Vec<cpal::Device> = cpal::default_host().input_devices()?.collect();
            if let Some(d) = devices
                .iter()
                .find(|d| d.to_string().to_lowercase().contains(&needle))
            {
                return Ok(d.clone());
            }
            let names: Vec<String> = devices.iter().map(|d| d.to_string()).collect();
            crate::warn!(
                "[recorder] No input device matching \"{name}\", using the default. Available: {}",
                names.join(" | ")
            );
            default_input()
        }
    }
}

/// Loudest RMS of the audio callbacks since the last `take_level()`, as f32 bits (non-negative floats
/// order like their bits, so `fetch_max` works).
static LEVEL: AtomicU32 = AtomicU32::new(0);

/// Loudest short-term RMS (linear, 0..1) of the microphone since the previous call; 0 when not recording.
/// Read by the overlay's waveform.
pub fn take_level() -> f32 {
    f32::from_bits(LEVEL.swap(0, Ordering::Relaxed))
}

/// RMS of a block without its DC offset (its mean), which some microphones have, and which would
/// otherwise read as constant loudness.
fn ac_rms(sum: f32, squares: f32, frames: usize) -> f32 {
    let n = frames as f32;
    let mean = sum / n;
    (squares / n - mean * mean).max(0.0).sqrt()
}

struct Captured {
    samples: Vec<f32>,
    rate: u32,
}

struct Active {
    stop_tx: mpsc::Sender<()>,
    thread: JoinHandle<Result<Captured>>,
}

/// A recording that was asked to stop: `finish()` (blocking) returns its 16 kHz samples.
pub struct StopHandle(Active);

impl StopHandle {
    pub fn finish(self) -> Vec<i16> {
        let _ = self.0.stop_tx.send(());
        match self.0.thread.join() {
            Ok(Ok(captured)) => {
                f32_to_i16(&resample(&captured.samples, captured.rate, SAMPLE_RATE))
            }
            Ok(Err(e)) => {
                crate::warn!("[recorder] read failed: {e}");
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }
}

pub struct Recorder {
    device: DeviceSetting,
    active: Option<Active>,
    last_device_name: Option<String>,
}

/// Called once if the microphone stops working while recording (unplugged, taken over...).
type OnFailure = Box<dyn FnOnce(String) + Send>;

/// The stream goes on after these: a glitch, or the system moved it to another device.
fn is_harmless(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun
    )
}

fn build_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    buffer: Arc<Mutex<Vec<f32>>>,
    on_failure: OnFailure,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let mut on_failure = Some(on_failure);
    let stream = device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            let mut buf = buffer.lock().unwrap();
            let (mut sum, mut squares) = (0.0f32, 0.0f32);
            let mut frames = 0usize;
            for frame in data.chunks(channels) {
                let total: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
                let mono = total / frame.len() as f32;
                sum += mono;
                squares += mono * mono;
                frames += 1;
                buf.push(mono);
            }
            if frames > 0 {
                let rms = ac_rms(sum, squares, frames);
                if rms.is_finite() {
                    LEVEL.fetch_max(rms.to_bits(), Ordering::Relaxed);
                }
            }
        },
        move |e: cpal::Error| {
            if is_harmless(e.kind()) {
                crate::warn!("[recorder] {e}");
            } else if let Some(on_failure) = on_failure.take() {
                on_failure(e.to_string());
            }
        },
        None,
    )?;
    Ok(stream)
}

fn open(
    device: &cpal::Device,
    buffer: Arc<Mutex<Vec<f32>>>,
    on_failure: OnFailure,
) -> Result<(cpal::Stream, u32)> {
    let supported = device.default_input_config()?;
    let rate = supported.sample_rate();
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_stream::<f32>(device, config, buffer, on_failure)?,
        SampleFormat::I16 => build_stream::<i16>(device, config, buffer, on_failure)?,
        SampleFormat::U16 => build_stream::<u16>(device, config, buffer, on_failure)?,
        SampleFormat::I32 => build_stream::<i32>(device, config, buffer, on_failure)?,
        SampleFormat::U32 => build_stream::<u32>(device, config, buffer, on_failure)?,
        SampleFormat::I8 => build_stream::<i8>(device, config, buffer, on_failure)?,
        SampleFormat::U8 => build_stream::<u8>(device, config, buffer, on_failure)?,
        SampleFormat::F64 => build_stream::<f64>(device, config, buffer, on_failure)?,
        other => bail!("unsupported microphone sample format {other:?}"),
    };
    stream.play()?;
    Ok((stream, rate))
}

impl Recorder {
    pub fn new(device: DeviceSetting) -> Self {
        Self {
            device,
            active: None,
            last_device_name: None,
        }
    }

    /// Change the configured device (config reload). Applies from the next recording.
    pub fn set_device(&mut self, device: DeviceSetting) {
        self.device = device;
    }

    /// Name of the device a recording would use right now.
    pub fn current_device_name(&self) -> String {
        match resolve_device(&self.device) {
            Ok(d) => d.to_string(),
            Err(e) => format!("(unavailable: {e})"),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.active.is_some()
    }

    /// `on_failure`: the microphone stopped working. What was captured so far is still there: `stop()`.
    pub fn start(&mut self, on_failure: impl FnOnce(String) + Send + 'static) -> Result<()> {
        if self.active.is_some() {
            return Ok(());
        }
        let setting = self.device.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        // cpal streams can't move between threads on every platform: each recording gets its own thread.
        let thread = std::thread::Builder::new().name("recorder".into()).spawn(
            move || -> Result<Captured> {
                let buffer = Arc::new(Mutex::new(Vec::with_capacity(48_000 * 30)));
                let opened = resolve_device(&setting).and_then(|device| {
                    open(&device, buffer.clone(), Box::new(on_failure))
                        .map(|(s, r)| (device.to_string(), s, r))
                });
                let (name, stream, rate) = match opened {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow!("{e}")));
                        return Err(e);
                    }
                };
                let _ = ready_tx.send(Ok(name));
                let _ = stop_rx.recv();
                drop(stream);
                let samples = std::mem::take(&mut *buffer.lock().unwrap());
                Ok(Captured { samples, rate })
            },
        )?;
        match ready_rx.recv() {
            Ok(Ok(name)) => {
                if self
                    .last_device_name
                    .as_ref()
                    .is_some_and(|last| *last != name)
                {
                    crate::say!("[recorder] Now using: {name}");
                }
                self.last_device_name = Some(name);
                self.active = Some(Active { stop_tx, thread });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("the recorder thread exited"))
            }
        }
    }

    /// Stop recording. The returned handle gives everything captured since start().
    pub fn stop(&mut self) -> Option<StopHandle> {
        let active = self.active.take()?;
        let _ = active.stop_tx.send(());
        Some(StopHandle(active))
    }

    pub fn release(&mut self) {
        if let Some(handle) = self.stop() {
            drop(handle.finish());
        }
    }
}

#[cfg(test)]
mod level_tests {
    use super::ac_rms;

    #[test]
    fn level_ignores_dc_offset() {
        // a square wave of amplitude 0.5 around a +0.4 offset: RMS 0.5, not 0.64
        let samples: Vec<f32> = (0..480)
            .map(|i| if i % 2 == 0 { 0.9 } else { -0.1 })
            .collect();
        let sum: f32 = samples.iter().sum();
        let squares: f32 = samples.iter().map(|s| s * s).sum();
        assert!((ac_rms(sum, squares, samples.len()) - 0.5).abs() < 1e-3);
        // a pure offset is silence
        assert!(ac_rms(0.4 * 480.0, 0.16 * 480.0, 480) < 1e-3);
    }
}
