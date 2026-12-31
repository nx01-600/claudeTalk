//! Whisper large-v3-turbo (q8_0) resident on the GPU through whisper.cpp
//! with Vulkan, unloaded after 30 idle minutes (voice-input/stt.py). See
//! native/bench/RESULTS.md for why this model and backend.
//!
//! The Silero VAD model tells the wake listener whether a burst of sound is
//! a voice at all before the GPU sees it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState, WhisperVadContext,
    WhisperVadContextParams,
};

pub const WHISPER_FILE: &str = "ggml-large-v3-turbo-q8_0.bin";
pub const VAD_FILE: &str = "ggml-silero-v6.2.0.bin";
const IDLE_UNLOAD: Duration = Duration::from_secs(1800);
/// The working buffers (~300 MB of video memory) go sooner: making them again
/// takes ~0.2 s, too slow for every burst the wake listener checks.
const IDLE_STATE: Duration = Duration::from_secs(60);
/// Encoder window of `hear`, in 20 ms steps: 10 s instead of Whisper's 30 s,
/// half the GPU time. Under 512 the model starts repeating itself.
const SHORT_CTX: i32 = 512;

pub fn models_dir() -> PathBuf {
    ct_core::paths::local_dir().join("models")
}

/// Whisper's initial prompt for a dictation language: the language pack's,
/// none when Whisper detects the language.
pub fn prompt_for(language: &str) -> String {
    let pack = ct_core::lang::cached();
    if pack.code == language {
        return pack.whisper_prompt.clone();
    }
    ct_core::lang::builtin(language).map(|p| p.whisper_prompt).unwrap_or_default()
}

/// whisper.cpp's `gpu_device` for the first discrete GPU, 0 when there is
/// none. whisper.cpp counts GPUs and iGPUs in Vulkan's order, and a hybrid
/// laptop (NVIDIA Optimus) lists its Intel iGPU first: Whisper ran there
/// about 50 times slower than on the RTX, too slow for the wake phrase.
fn pick_gpu() -> i32 {
    use whisper_rs_sys::*;
    let mut gpus = 0;
    unsafe {
        for i in 0..ggml_backend_dev_count() {
            let dev = ggml_backend_dev_get(i);
            let kind = ggml_backend_dev_type(dev);
            if kind != ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU && kind != ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU {
                continue;
            }
            if kind == ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU {
                let name = std::ffi::CStr::from_ptr(ggml_backend_dev_description(dev)).to_string_lossy();
                println!("[model] gpu: {name}");
                return gpus;
            }
            gpus += 1;
        }
    }
    0
}

struct Loaded {
    ctx: WhisperContext,
    state: Option<WhisperState>,
    /// The state last ran with SHORT_CTX. whisper.cpp would detect the
    /// language of the next audio with that window too.
    short: bool,
}

struct Inner {
    model: Option<Loaded>,
    last_use: Instant,
    gpu_failed: bool,
}

/// Shared transcriber. `transcribe` is serialized: the wake listener and a
/// dictation never run the model at the same time (v0.5 could).
#[derive(Clone)]
pub struct Transcriber(Arc<Mutex<Inner>>);

impl Transcriber {
    pub fn new() -> Self {
        let t = Self(Arc::new(Mutex::new(Inner { model: None, last_use: Instant::now(), gpu_failed: false })));
        let weak = Arc::downgrade(&t.0);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            let Some(inner) = weak.upgrade() else { return };
            let mut g = inner.lock().unwrap();
            if g.model.is_some() && g.last_use.elapsed() > IDLE_UNLOAD {
                g.model = None;
                println!("[model] unloaded");
            } else if g.last_use.elapsed() > IDLE_STATE {
                if let Some(m) = g.model.as_mut() {
                    m.state = None;
                }
            }
        });
        t
    }

    fn ensure_loaded(g: &mut Inner) -> Result<(), String> {
        if g.model.is_some() {
            return Ok(());
        }
        let path = models_dir().join(WHISPER_FILE);
        if !path.exists() {
            return Err("model not downloaded yet".into());
        }
        println!("[model] loading");
        let device = pick_gpu();
        let load = |gpu: bool| {
            let mut p = WhisperContextParameters::default();
            p.use_gpu(gpu);
            p.gpu_device(device);
            p.flash_attn(true); // same accuracy, about half the GPU time, less memory
            WhisperContext::new_with_params(&path, p)
        };
        let ctx = match (!g.gpu_failed).then(|| load(true)) {
            Some(Ok(c)) => c,
            _ => {
                // No usable GPU: CPU works everywhere, just slower.
                g.gpu_failed = true;
                println!("[model] gpu unavailable, using cpu");
                load(false).map_err(|e| e.to_string())?
            }
        };
        g.model = Some(Loaded { ctx, state: None, short: false });
        println!("[model] loaded");
        Ok(())
    }

    /// Loads the model and runs it once on silence, so the first real
    /// dictation doesn't pay for the upload or the Vulkan pipelines.
    pub fn warm_up(&self) {
        let _ = self.transcribe(&vec![0.0; 16_000], Some("es"), "");
    }

    /// `language` None = detect, which costs a second full encoder pass.
    pub fn transcribe(&self, pcm: &[f32], language: Option<&str>, prompt: &str) -> Result<String, String> {
        self.run(pcm, language, prompt, false)
    }

    /// A few seconds of audio (10 at most), to look for a phrase in it, for
    /// a quarter of the GPU time of `transcribe` with detection. No prompt: one
    /// that says "Claude" nudges Whisper into it.
    pub fn hear(&self, pcm: &[f32], language: &str) -> Result<String, String> {
        self.run(pcm, Some(language), "", true)
    }

    fn run(&self, pcm: &[f32], language: Option<&str>, prompt: &str, short: bool) -> Result<String, String> {
        let mut g = self.0.lock().unwrap();
        Self::ensure_loaded(&mut g)?;
        g.last_use = Instant::now();
        let loaded = g.model.as_mut().unwrap();
        if loaded.short && language.is_none() {
            loaded.state = None;
        }
        if loaded.state.is_none() {
            loaded.state = Some(loaded.ctx.create_state().map_err(|e| e.to_string())?);
        }
        loaded.short = short;
        let state = loaded.state.as_mut().unwrap();
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(Some(language.unwrap_or("auto")));
        if !prompt.is_empty() {
            p.set_initial_prompt(prompt);
        }
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        p.set_no_context(true);
        p.set_suppress_blank(true);
        if short {
            p.set_audio_ctx(SHORT_CTX);
        }
        if let Err(e) = state.full(p, pcm) {
            loaded.state = None; // may be left half done (GPU lost, out of memory)
            return Err(e.to_string());
        }
        let mut text = String::new();
        for seg in state.as_iter() {
            text.push_str(&seg.to_string());
        }
        g.last_use = Instant::now();
        Ok(text.trim().to_string())
    }
}

/// Silero VAD on the CPU, for the wake listener's bursts.
pub struct Vad(Option<WhisperVadContext>);

unsafe impl Send for Vad {}

impl Vad {
    pub fn load() -> Self {
        let path = models_dir().join(VAD_FILE);
        if !path.exists() {
            return Self(None);
        }
        let mut p = WhisperVadContextParams::new();
        p.set_use_gpu(false);
        p.set_n_threads(1);
        Self(WhisperVadContext::new(&path.to_string_lossy(), p).ok())
    }

    /// True when the audio holds speech. Without the model every burst
    /// counts as speech (v0.5 behavior).
    pub fn has_speech(&mut self, pcm: &[f32]) -> bool {
        let Some(ctx) = self.0.as_mut() else { return true };
        if ctx.detect_speech(pcm).is_err() {
            return true;
        }
        // ~32 ms frames: a syllable or more above 0.5.
        ctx.probabilities().iter().filter(|&&p| p > 0.5).count() >= 3
    }
}
