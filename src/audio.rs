use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU8, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use serde::{Deserialize, Serialize};

pub const OUTPUT_RATE: u32 = 16_000;
const MAX_SAMPLES: usize = OUTPUT_RATE as usize * 60 * 10;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Microphone {
    pub id: String,
    pub name: String,
}

pub fn microphones() -> Result<Vec<Microphone>, String> {
    let devices = cpal::default_host()
        .input_devices()
        .map_err(|e| format!("Не удалось получить список микрофонов: {e}"))?;
    let mut inputs = Vec::new();
    for device in devices {
        let Ok(id) = device.id() else { continue };
        let id = id.to_string();
        let name = device
            .description()
            .map(|d| {
                // WASAPI includes the Windows friendly name as extended metadata.
                d.extended()
                    .first()
                    .cloned()
                    .unwrap_or_else(|| d.name().to_owned())
            })
            .unwrap_or_else(|_| id.clone());
        inputs.push(Microphone { id, name });
    }
    inputs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    for group in inputs.chunk_by_mut(|a, b| a.name == b.name) {
        if group.len() > 1 {
            for (index, input) in group.iter_mut().enumerate() {
                input.name = format!("{} · №{}", input.name, index + 1);
            }
        }
    }
    Ok(inputs)
}

#[derive(Clone, Default)]
pub struct InputLevel(Arc<AtomicU8>);

impl InputLevel {
    fn observe(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mean_square = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        // Map RMS from -60 to 0 dBFS onto the display scale. Silence stays at zero.
        let db = 10.0 * mean_square.max(1e-6).log10();
        let percent = ((db + 60.0) * (100.0 / 60.0)).clamp(0.0, 100.0).round() as u8;
        self.0.fetch_max(percent, Ordering::Relaxed);
    }

    pub fn take_percent(&self) -> u8 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

pub struct Recorder {
    stream: cpal::Stream,
    capture: Arc<Mutex<Capture>>,
    pub level: InputLevel,
}

impl Recorder {
    pub fn start(selected: Option<&Microphone>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = match selected {
            None => host.default_input_device()
                .ok_or("Микрофон не найден. Выберите устройство ввода в Windows.")?,
            Some(mic) => mic.id.parse::<cpal::DeviceId>().ok()
                .and_then(|id| host.device_by_id(&id))
                .filter(|device| device.supports_input())
                .ok_or_else(|| format!("Микрофон «{}» недоступен. Подключите его или выберите другой в настройках.", mic.name))?,
        };
        let supported = device
            .default_input_config()
            .map_err(|e| format!("Не удалось получить параметры микрофона: {e}"))?;
        let config = supported.config();
        if config.channels == 0 || config.sample_rate == 0 {
            return Err("Микрофон сообщил неверные параметры записи.".into());
        }
        let capture = Capture::new(config.sample_rate);
        let level = capture.level.clone();
        let capture = Arc::new(Mutex::new(capture));
        let stream = match supported.sample_format() {
            SampleFormat::I8 => input_stream::<i8>(&device, &config, &capture),
            SampleFormat::I16 => input_stream::<i16>(&device, &config, &capture),
            SampleFormat::I24 => input_stream::<cpal::I24>(&device, &config, &capture),
            SampleFormat::I32 => input_stream::<i32>(&device, &config, &capture),
            SampleFormat::I64 => input_stream::<i64>(&device, &config, &capture),
            SampleFormat::U8 => input_stream::<u8>(&device, &config, &capture),
            SampleFormat::U16 => input_stream::<u16>(&device, &config, &capture),
            SampleFormat::U24 => input_stream::<cpal::U24>(&device, &config, &capture),
            SampleFormat::U32 => input_stream::<u32>(&device, &config, &capture),
            SampleFormat::U64 => input_stream::<u64>(&device, &config, &capture),
            SampleFormat::F32 => input_stream::<f32>(&device, &config, &capture),
            SampleFormat::F64 => input_stream::<f64>(&device, &config, &capture),
            format => {
                return Err(format!(
                    "Микрофон использует неподдерживаемый формат {format}."
                ));
            }
        }
        .map_err(|e| {
            format!("Не удалось открыть микрофон. Проверьте разрешение на запись в Windows. {e}")
        })?;
        stream
            .play()
            .map_err(|e| format!("Не удалось начать запись: {e}"))?;
        Ok(Self { stream, capture, level })
    }

    pub fn error(&self) -> Option<String> {
        match self.capture.lock() {
            Ok(capture) => capture.error.clone(),
            Err(_) => Some("Запись прервана из-за ошибки обработки звука.".into()),
        }
    }

    pub fn at_limit(&self) -> bool {
        self.capture
            .lock()
            .is_ok_and(|capture| capture.samples.len() == MAX_SAMPLES)
    }

    pub fn finish(self) -> Result<Vec<f32>, String> {
        drop(self.stream);
        let mut capture = self.capture.lock().map_err(|_| "Ошибка обработки звука.")?;
        if let Some(error) = capture.error.take() {
            return Err(error);
        }
        if capture.samples.is_empty() {
            return Err("Микрофон не успел передать звук. Попробуйте записать ещё раз.".into());
        }
        // Complete the last input frame's duration when upsampling.
        let last = capture.previous.unwrap_or_default();
        while capture.next_tick < OUTPUT_RATE && capture.samples.len() < MAX_SAMPLES {
            capture.samples.push(last.clamp(-1.0, 1.0));
            capture.next_tick += capture.input_rate;
        }
        Ok(std::mem::take(&mut capture.samples))
    }
}

fn input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    capture: &Arc<Mutex<Capture>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let samples = Arc::clone(capture);
    let errors = Arc::clone(capture);
    let channels = usize::from(config.channels);
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            if let Ok(mut capture) = samples.lock()
                && capture.error.is_none()
                && let Err(error) = capture.ingest(data, channels)
            {
                capture.error = Some(error);
            }
        },
        move |error| {
            if let Ok(mut capture) = errors.lock() {
                capture
                    .error
                    .get_or_insert_with(|| format!("Микрофон прервал запись: {error}"));
            }
        },
        None,
    )
}

struct Capture {
    level: InputLevel,
    input_rate: u32,
    filters: Option<[LowPass; 2]>,
    previous: Option<f32>,
    // Time until the next output sample, in 1/(input_rate * OUTPUT_RATE) seconds.
    next_tick: u32,
    samples: Vec<f32>,
    error: Option<String>,
}

impl Capture {
    fn new(input_rate: u32) -> Self {
        // Two cascaded Butterworth sections attenuate frequencies above the
        // output Nyquist frequency before decimation.
        let filters = (input_rate > OUTPUT_RATE)
            .then(|| [0.541_196_1, 1.306_562_96].map(|q| LowPass::new(input_rate, 7_200.0, q)));
        Self {
            level: InputLevel::default(),
            input_rate,
            filters,
            previous: None,
            next_tick: input_rate,
            samples: Vec::with_capacity(OUTPUT_RATE as usize),
            error: None,
        }
    }

    fn ingest<T: Sample>(&mut self, data: &[T], channels: usize) -> Result<(), String>
    where
        f32: FromSample<T>,
    {
        let start = self.samples.len();
        'frames: for frame in data.chunks_exact(channels) {
            if self.samples.len() == MAX_SAMPLES {
                break;
            }
            let mut mono =
                frame.iter().map(|&s| s.to_sample::<f32>()).sum::<f32>() / channels as f32;
            if !mono.is_finite() {
                return Err("Микрофон передал повреждённые данные.".into());
            }
            if let Some(filters) = &mut self.filters {
                let filtered = filters[0].process(mono.into());
                mono = filters[1].process(filtered) as f32;
            }
            if let Some(previous) = self.previous.replace(mono) {
                while self.next_tick <= OUTPUT_RATE {
                    let t = self.next_tick as f32 / OUTPUT_RATE as f32;
                    self.samples
                        .push((previous + (mono - previous) * t).clamp(-1.0, 1.0));
                    if self.samples.len() == MAX_SAMPLES {
                        break 'frames;
                    }
                    self.next_tick += self.input_rate;
                }
                self.next_tick -= OUTPUT_RATE;
            } else {
                self.samples.push(mono.clamp(-1.0, 1.0));
            }
        }
        self.level.observe(&self.samples[start..]);
        Ok(())
    }
}

// Normalized biquad coefficients, transposed direct form II.
struct LowPass {
    b0: f64,
    b1: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl LowPass {
    fn new(rate: u32, cutoff: f64, q: f64) -> Self {
        let w = std::f64::consts::TAU * cutoff / f64::from(rate);
        let alpha = w.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b1 = (1.0 - w.cos()) / a0;
        Self {
            b0: b1 / 2.0,
            b1,
            a1: -2.0 * w.cos() / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let output = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * output + self.z2;
        self.z2 = self.b0 * x - self.a2 * output;
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_unsigned_stereo_around_its_silence_level() {
        let mut capture = Capture::new(OUTPUT_RATE);
        capture.ingest(&[128_u8, 128, 192, 128, 0, 0], 2).unwrap();
        assert_eq!(capture.samples, [0.0, 0.25, -1.0]);
    }

    #[test]
    fn interpolates_a_lower_rate_across_callback_boundaries() {
        let mut capture = Capture::new(8_000);
        capture.ingest(&[0.0_f32], 1).unwrap();
        capture.ingest(&[0.5_f32, 1.0], 1).unwrap();
        assert_eq!(capture.samples, [0.0, 0.25, 0.5, 0.75, 1.0]);
    }

    #[test]
    fn preserves_captured_audio_when_limit_is_reached_mid_callback() {
        let mut capture = Capture::new(8_000);
        capture.samples = vec![0.0; MAX_SAMPLES - 2];
        capture.ingest(&[0.0_f32, 0.8, 0.9], 1).unwrap();
        capture.ingest(&[0.5_f32], 1).unwrap();
        assert_eq!(capture.samples.len(), MAX_SAMPLES);
        assert_eq!(&capture.samples[MAX_SAMPLES - 2..], &[0.0, 0.4]);
    }

    #[test]
    fn converts_fractional_rates_without_drift_or_folded_high_frequencies() {
        let rate = 44_100;
        for (tone, expected_rms) in [(1_000.0, 0.69..0.72), (15_000.0, 0.0..0.02)] {
            let mut capture = Capture::new(rate);
            let input: Vec<f32> = (0..rate)
                .map(|i| {
                    (std::f64::consts::TAU * tone * f64::from(i) / f64::from(rate)).sin() as f32
                })
                .collect();
            for chunk in input.chunks(97) {
                capture.ingest(chunk, 1).unwrap();
            }
            assert_eq!(capture.samples.len(), OUTPUT_RATE as usize);
            let settled = &capture.samples[100..];
            let rms = (settled.iter().map(|x| x * x).sum::<f32>() / settled.len() as f32).sqrt();
            assert!(expected_rms.contains(&rms), "tone={tone}, rms={rms}");
        }
    }
}
