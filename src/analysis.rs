// The equalizer under the song's name (in twelve looks: clicking it picks the next,
// a right-click lists them all). The music passes through a Tap on its way to
// the speakers, which keeps the last moment of sound; every frame, a Fourier transform
// splits that moment into frequencies, and each bar shows how loud its range is.
use rodio::Source;
use rustfft::{FftPlanner, num_complex::Complex};
use std::sync::{Arc, Mutex};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW: usize = 2048; // samples per analysis (about 46 ms of music)
pub const BARS: usize = 40;
pub const WAVE: usize = 128; // points of the wave line
pub const PAST: usize = 240; // moments remembered for the looks that show time passing (8 seconds)
const MOMENT: Duration = Duration::from_millis(33);

// The equalizer's looks, in the order clicking goes through them (preferences.json keeps the number)
pub const LOOKS: [&str; 12] = [
    "Bars", "Wave line", "Filled spectrum", "Falling caps", "Dots", "Mirrored wave",
    "Centre-out", "LED segments", "Ribbons", "Orbs", "Loudness trail", "Spectrogram",
];
// The ones that show the last seconds (they keep moving a little after the music stops)
pub fn shows_the_past(look: usize) -> bool {
    look >= 10
}

// The last WINDOW samples (mono), shared between the sound thread and the screen
#[derive(Clone, Default)]
pub struct Recent {
    inner: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    samples: Vec<f32>,
    sample_rate: u32,
}

impl Recent {
    fn push(&self, chunk: &[f32], sample_rate: u32) {
        if let Ok(mut shared) = self.inner.lock() {
            shared.sample_rate = sample_rate;
            shared.samples.extend_from_slice(chunk);
            let extra = shared.samples.len().saturating_sub(WINDOW);
            shared.samples.drain(..extra);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut shared) = self.inner.lock() {
            shared.samples.clear();
        }
    }
}

// Passes the music through unchanged, keeping a copy of it (mixed down to mono)
pub struct Tap<S> {
    inner: S,
    recent: Recent,
    chunk: Vec<f32>,
    channel: u16,
    sum: f32,
}

impl<S: Source> Tap<S> {
    pub fn new(inner: S, recent: Recent) -> Tap<S> {
        Tap { inner, recent, chunk: Vec::with_capacity(512), channel: 0, sum: 0.0 }
    }
}

impl<S: Source> Iterator for Tap<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<rodio::Sample> {
        let sample = self.inner.next()?;
        let channels = self.inner.channels().get();
        self.sum += sample;
        self.channel += 1;
        if self.channel >= channels {
            self.chunk.push(self.sum / channels as f32);
            self.channel = 0;
            self.sum = 0.0;
            if self.chunk.len() >= 512 {
                // handed over in pieces, so the sound thread rarely waits for the lock
                self.recent.push(&self.chunk, self.inner.sample_rate().get());
                self.chunk.clear();
            }
        }
        Some(sample)
    }
}

impl<S: Source> Source for Tap<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> rodio::ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, position: Duration) -> Result<(), rodio::source::SeekError> {
        self.recent.clear();
        self.inner.try_seek(position)
    }
}

// Turns the recent sound into bar heights (0 to 1), smoothed so the bars rise quickly
// and fall slowly, like the web version's
pub struct Spectrum {
    fft: Arc<dyn rustfft::Fft<f32>>,
    window: Vec<f32>,             // a Hann window, worked out once
    buffer: Vec<Complex<f32>>,    // the moment being analysed (used again every frame)
    scratch: Vec<Complex<f32>>,
    pub levels: [f32; BARS],
    pub caps: [f32; BARS],  // a small cap on every bar: pushed up by it, then falling slowly
    pub wave: [f32; WAVE],  // the sound itself, as a line (-1 to 1)
    pub past: VecDeque<[f32; BARS]>, // the bars of the last seconds, the newest last
    pub loudness: VecDeque<f32>,     // and how loud it was overall (0 to 1)
    kept_at: Instant,
    quiet: usize, // silent moments in a row (once the whole past is silent, nothing moves)
    peak: f32, // the loudest bar lately: quiet songs still fill the bars
    wave_peak: f32, // the same for the wave line
}

impl Default for Spectrum {
    fn default() -> Self {
        let fft = FftPlanner::new().plan_fft_forward(WINDOW);
        let zero = Complex { re: 0.0, im: 0.0 };
        Spectrum {
            window: (0..WINDOW).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (WINDOW - 1) as f32).cos()).collect(),
            buffer: vec![zero; WINDOW],
            scratch: vec![zero; fft.get_inplace_scratch_len()],
            fft,
            levels: [0.0; BARS],
            caps: [0.0; BARS],
            wave: [0.0; WAVE],
            past: VecDeque::with_capacity(PAST),
            loudness: VecDeque::with_capacity(PAST),
            kept_at: Instant::now(),
            quiet: PAST,
            peak: 0.3,
            wave_peak: 0.3,
        }
    }
}

impl Spectrum {
    // Returns true while the bars are still moving (past: the look on screen shows the
    // last seconds, which move on until they've scrolled away)
    pub fn update(&mut self, recent: &Recent, playing: bool, past: bool) -> bool {
        // The recent sound goes straight into the buffer, through a Hann window (so the
        // edges of the moment don't add false frequencies)
        let mut wave = [0.0f32; WAVE];
        let rate = match recent.inner.lock() {
            Ok(shared) if playing && shared.samples.len() == WINDOW => {
                // The wave line: the last 1024 samples or so, starting where the sound
                // crosses zero going up (so the line stands still instead of sliding)
                let samples = &shared.samples;
                let span = WAVE * 8;
                let start = (1..WINDOW - span).find(|&i| samples[i - 1] <= 0.0 && samples[i] > 0.0).unwrap_or(0);
                for (point, piece) in wave.iter_mut().zip(samples[start..start + span].chunks(8)) {
                    *point = piece.iter().sum::<f32>() / 8.0;
                }
                for ((slot, sample), w) in self.buffer.iter_mut().zip(&shared.samples).zip(&self.window) {
                    *slot = Complex { re: sample * w, im: 0.0 };
                }
                Some(shared.sample_rate.max(1))
            }
            _ => None,
        };
        let mut target = [0.0f32; BARS];
        if let Some(rate) = rate {
            self.fft.process_with_scratch(&mut self.buffer, &mut self.scratch);
            let buffer = &self.buffer;
            let bin_hz = rate as f32 / WINDOW as f32;
            // Higher bars cover wider ranges, the way we hear pitch (40 Hz to 14 kHz)
            for (bar, level) in target.iter_mut().enumerate() {
                let low = 40.0 * (14000.0f32 / 40.0).powf(bar as f32 / BARS as f32);
                let high = 40.0 * (14000.0f32 / 40.0).powf((bar + 1) as f32 / BARS as f32);
                let (first, last) = ((low / bin_hz) as usize, ((high / bin_hz) as usize).max((low / bin_hz) as usize + 1));
                let bins = &buffer[first.min(WINDOW / 2)..last.min(WINDOW / 2)];
                let power = bins.iter().map(|c| c.norm()).fold(0.0f32, f32::max) / (WINDOW as f32 / 4.0);
                let db = 20.0 * power.max(1e-9).log10();
                *level = ((db + 70.0) / 60.0).clamp(0.0, 1.0); // -70 dB (silent) to -10 dB (loud)
            }
            let loudest = target.iter().copied().fold(0.0f32, f32::max);
            self.peak = (self.peak * 0.995).max(loudest).max(0.25);
            for level in &mut target {
                *level = (*level / self.peak).min(1.0).powf(1.4);
            }
        }
        let mut moving = false;
        // The wave fills its height for quiet songs too, and settles to a flat line in silence
        let loudest = wave.iter().fold(0.0f32, |most, point| most.max(point.abs()));
        self.wave_peak = (self.wave_peak * 0.99).max(loudest).max(0.05);
        for (point, target) in self.wave.iter_mut().zip(wave) {
            *point += (target / self.wave_peak - *point) * 0.5;
            if point.abs() > 0.004 {
                moving = true;
            } else {
                *point = 0.0;
            }
        }
        for (level, target) in self.levels.iter_mut().zip(target) {
            let speed = if target > *level { 0.6 } else { 0.18 };
            *level += (target - *level) * speed;
            if *level > 0.002 {
                moving = true;
            } else {
                *level = 0.0;
            }
        }
        for (cap, level) in self.caps.iter_mut().zip(self.levels) {
            *cap = level.max(*cap - 0.012);
            moving |= *cap > 0.0;
        }
        // The last seconds, kept 30 times a second whatever the screen's own pace is
        if self.kept_at.elapsed() >= MOMENT && (moving || self.quiet < PAST) {
            self.kept_at = Instant::now();
            self.quiet = if moving { 0 } else { self.quiet + 1 };
            if self.past.len() == PAST {
                self.past.pop_front();
                self.loudness.pop_front();
            }
            self.past.push_back(self.levels);
            self.loudness.push_back(self.levels.iter().sum::<f32>() / BARS as f32);
        }
        moving || (past && self.quiet < PAST)
    }
}
