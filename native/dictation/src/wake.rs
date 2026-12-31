//! Hands-free start: listens for "Oye Claude" (or the user's own phrase)
//! and starts a dictation (voice-input/wake.py).
//!
//! A cheap energy check splits the mic stream into short bursts. v0.5 sent
//! every burst to Whisper; now Silero VAD first checks it is a voice, so
//! knocks, music beats and fans never reach the GPU. The Whisper model
//! already resident for dictation then reads the burst, and the same
//! matching as v0.5 decides.
//!
//! Listens only while `should_listen()` (gear toggle AND talk mode on) and
//! steps aside while a dictation runs. While Claude is talking it keeps
//! listening, but only the full "oye Claude" form counts then.

use crate::audio::{self, Mic, BLOCK_MS};
use crate::stt::{Transcriber, Vad};
use regex::Regex;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

const PREROLL_MS: usize = 300;
const BURST_END_MS: usize = 350;
const BURST_MIN_MS: usize = 300;
const BURST_MAX_MS: usize = 2500;
const FLOOR_WINDOW_MS: usize = 4000;
use audio::MIN_FLOOR;
const TTS_TAIL: Duration = Duration::from_millis(800);
const SHORT_WORDS: usize = 3;
const MAX_WAKE_MARGIN: f32 = 3.0;
pub const DEFAULT_PHRASE: &str = "oye claude";
const PHRASE_SIMILARITY: f64 = 0.75;
const PHRASE_LEAD_WORDS: usize = 2;

const NAMES: &str = r"(claude|claud|clod|clode|cloud|clau|claus|klaus|claudio|glod|klod|clo)";
const CALLS: &str = r"(oye|oje|oyi|oj|oy|oi|hey|ey|ei|oiga|okay|ok|roger)";

fn wake_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^(?:\w+\s+){{0,2}}{CALLS}\s+{NAMES}\b|{CALLS}\s+{NAMES}$")).unwrap())
}

fn short_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!("^{NAMES}$")).unwrap())
}

/// Lowercase, accents and punctuation off, spaces collapsed.
pub fn normalize(text: &str) -> String {
    let plain: String = text
        .to_lowercase()
        .nfkd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .map(|c| if c.is_alphanumeric() || c == '_' || c.is_whitespace() { c } else { ' ' })
        .collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// difflib.SequenceMatcher(None, a, b).ratio(), on characters. autojunk
/// never kicks in for strings this short (< 200 chars).
pub fn seq_ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    fn matches(a: &[char], b: &[char]) -> usize {
        // longest common substring, earliest in a, then earliest in b
        let (mut best, mut bi, mut bj) = (0usize, 0usize, 0usize);
        let mut prev = vec![0usize; b.len() + 1];
        for i in 0..a.len() {
            let mut cur = vec![0usize; b.len() + 1];
            for j in 0..b.len() {
                if a[i] == b[j] {
                    cur[j + 1] = prev[j] + 1;
                    let len = cur[j + 1];
                    let (si, sj) = (i + 1 - len, j + 1 - len);
                    if len > best || (len == best && (si < bi || (si == bi && sj < bj))) {
                        best = len;
                        bi = si;
                        bj = sj;
                    }
                }
            }
            prev = cur;
        }
        if best == 0 {
            return 0;
        }
        best + matches(&a[..bi], &b[..bj]) + matches(&a[bi + best..], &b[bj + best..])
    }
    2.0 * matches(&a, &b) as f64 / (a.len() + b.len()) as f64
}

fn matches_custom(text: &str, phrase: &str) -> bool {
    let words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    let n = phrase.split(' ').count() as isize;
    let spare = words.len() as isize - n;
    // the first positions (after up to two stray words) and the very end
    let mut starts: Vec<isize> = if spare >= 0 { (0..=spare.min(PHRASE_LEAD_WORDS as isize)).collect() } else { Vec::new() };
    starts.push(spare);
    for start in starts {
        if start < 0 {
            continue;
        }
        let end = ((start + n) as usize).min(words.len());
        let window = words[start as usize..end].join(" ");
        if seq_ratio(&window, phrase) >= PHRASE_SIMILARITY {
            return true;
        }
    }
    false
}

/// strict: only the full "oye/hey + name" form (while Claude is talking).
/// `phrase` is the one set in the gear; "Oye Claude" and "Hey Claude" (the
/// Spanish and English defaults) have their own tuned matching.
pub fn is_wake_phrase(text: &str, strict: bool, phrase: &str) -> bool {
    let text = normalize(text);
    let mut phrase = normalize(phrase);
    if phrase.is_empty() {
        phrase = DEFAULT_PHRASE.into();
    }
    if phrase != DEFAULT_PHRASE && phrase != "hey claude" {
        return matches_custom(&text, &phrase);
    }
    if wake_re().is_match(&text) {
        return true;
    }
    if strict {
        return false;
    }
    let words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    !words.is_empty() && words.len() <= SHORT_WORDS && short_re().is_match(words[words.len() - 1])
}

/// The text without the stop phrase at its end ("Arregla el bug. Listo,
/// Claude." -> "Arregla el bug."), or None when it doesn't end with it.
/// Whisper may join two words, so one word less is tried too (not one more:
/// "pregúntale esto a Claude" is 80 % like "listo claude").
pub fn strip_stop_phrase(text: &str, phrase: &str) -> Option<String> {
    let phrase = normalize(phrase);
    if phrase.is_empty() {
        return None;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let n = phrase.split(' ').count();
    for take in [n, n.saturating_sub(1)] {
        if take == 0 || take > words.len() {
            continue;
        }
        let cut = words.len() - take;
        if seq_ratio(&normalize(&words[cut..].join(" ")), &phrase) >= PHRASE_SIMILARITY {
            let rest = words[..cut].join(" ");
            return Some(rest.trim_end_matches(|c: char| c == ',' || c == ';' || c == ':' || c.is_whitespace()).to_string());
        }
    }
    None
}

/// Claude's voice may be on the speakers: a phrase is playing or queued.
pub fn claude_is_talking() -> bool {
    crate::signals::speaking() || !ct_core::queue::pending().is_empty()
}

pub struct Hooks {
    pub should_listen: Box<dyn Fn() -> bool + Send>,
    pub is_busy: Box<dyn Fn() -> bool + Send>,
    pub margin: Box<dyn Fn() -> f32 + Send>,
    pub language: Box<dyn Fn() -> String + Send>,
    pub phrase: Box<dyn Fn() -> String + Send>,
    /// The stop phrase ("" when off): heard alone it ends nothing, and must not start a dictation.
    pub stop_phrase: Box<dyn Fn() -> String + Send>,
    pub on_wake: Box<dyn Fn() + Send>,
}

pub fn spawn(transcriber: Transcriber, hooks: Hooks) {
    std::thread::spawn(move || {
        // Loaded on first use: it starts the GPU drivers, which an idle
        // daemon with the wake phrase off shouldn't pay for.
        let mut vad: Option<Vad> = None;
        let mut was_on = false;
        loop {
            let on = (hooks.should_listen)();
            if on != was_on {
                println!("[wake] {}", if on { format!("listening for {:?}", (hooks.phrase)()) } else { "off".into() });
                was_on = on;
            }
            if !on || (hooks.is_busy)() {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            match Mic::open() {
                Ok(mic) => listen(&mic, &transcriber, vad.get_or_insert_with(Vad::load), &hooks),
                Err(e) => {
                    println!("[wake] mic error: {e}; retrying");
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });
}

/// Cuts the mic stream into bursts of sound worth checking.
struct Splitter {
    preroll: VecDeque<Vec<f32>>,
    recent: VecDeque<f32>,
    burst: Vec<Vec<f32>>,
    loud_ms: usize,
    quiet_ms: usize,
    strict: bool,
}

impl Splitter {
    fn new() -> Self {
        Self {
            preroll: VecDeque::with_capacity(PREROLL_MS / BLOCK_MS),
            recent: VecDeque::with_capacity(FLOOR_WINDOW_MS / BLOCK_MS),
            burst: Vec::new(),
            loud_ms: 0,
            quiet_ms: 0,
            strict: false,
        }
    }

    fn keep_preroll(&mut self, block: Vec<f32>) {
        if self.preroll.len() == PREROLL_MS / BLOCK_MS {
            self.preroll.pop_front();
        }
        self.preroll.push_back(block);
    }

    /// One block in; a finished burst out, and whether Claude was talking
    /// during any of it.
    fn push(&mut self, block: Vec<f32>, margin: f32, over_claude: bool) -> Option<(Vec<f32>, bool)> {
        let level = audio::rms(&block);
        if self.recent.len() == FLOOR_WINDOW_MS / BLOCK_MS {
            self.recent.pop_front();
        }
        self.recent.push_back(level);
        if self.recent.len() < (FLOOR_WINDOW_MS / BLOCK_MS) / 4 {
            self.keep_preroll(block);
            return None;
        }
        let floor = audio::percentile(self.recent.make_contiguous(), 20.0).max(MIN_FLOOR);
        let loud = level > floor * margin.min(MAX_WAKE_MARGIN);

        if self.burst.is_empty() {
            if loud {
                self.burst = self.preroll.iter().cloned().collect();
                self.burst.push(block);
                self.loud_ms = BLOCK_MS;
                self.quiet_ms = 0;
                self.strict = over_claude;
            } else {
                self.keep_preroll(block);
            }
            return None;
        }
        self.burst.push(block);
        self.strict |= over_claude;
        if loud {
            self.loud_ms += BLOCK_MS;
            self.quiet_ms = 0;
        } else {
            self.quiet_ms += BLOCK_MS;
        }
        if self.quiet_ms < BURST_END_MS && self.burst.len() * BLOCK_MS < BURST_MAX_MS {
            return None;
        }
        let pcm = self.burst.concat();
        self.burst.clear();
        self.preroll.clear();
        (self.loud_ms >= BURST_MIN_MS).then_some((pcm, self.strict))
    }
}

/// Holds the mic open until paused; returns so a dictation can use it.
fn listen(mic: &Mic, transcriber: &Transcriber, vad: &mut Vad, h: &Hooks) {
    let paused = || !(h.should_listen)() || (h.is_busy)();
    let mut splitter = Splitter::new();
    let mut talking_until = Instant::now();
    let mut checked_at = Instant::now();
    let mut talking = false;
    while !paused() {
        let Some(block) = mic.read() else { return };
        // The queue folder is read at most every 150 ms (v0.5: every block).
        if checked_at.elapsed() > Duration::from_millis(150) {
            // Another mic or noise setting picked in the gear panel: reopen.
            if mic.stale() {
                return;
            }
            talking = claude_is_talking();
            checked_at = Instant::now();
        } else if crate::signals::speaking() {
            talking = true;
        }
        if talking {
            talking_until = Instant::now() + TTS_TAIL;
        }
        let over_claude = Instant::now() < talking_until;
        if let Some((pcm, strict)) = splitter.push(block, (h.margin)(), over_claude) {
            if check(&pcm, strict, transcriber, vad, h) {
                return; // the dictation takes the mic from here
            }
        }
    }
}

fn check(pcm: &[f32], strict: bool, transcriber: &Transcriber, vad: &mut Vad, h: &Hooks) -> bool {
    if !(h.should_listen)() || (h.is_busy)() || !vad.has_speech(pcm) {
        return false;
    }
    let text = match transcriber.hear(pcm, &(h.language)()) {
        Ok(t) => t,
        Err(e) => {
            println!("[wake] transcription failed: {e}");
            return false;
        }
    };
    if text.is_empty() {
        return false;
    }
    // "Listo Claude" said after a dictation already ended would match "Claude" alone
    let hit = is_wake_phrase(&text, strict, &(h.phrase)()) && strip_stop_phrase(&text, &(h.stop_phrase)()).is_none();
    // Not the text: the wake listener hears everything said near the mic.
    println!("[wake] heard {} words{}", text.split_whitespace().count(), if hit { " -> wake" } else { "" });
    if hit && (h.should_listen)() && !(h.is_busy)() {
        (h.on_wake)();
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_default_uses_tuned_matching() {
        assert!(is_wake_phrase("Hey Cloud.", false, "Hey Claude"));
        assert!(is_wake_phrase("hey claude, what's up", true, "Hey Claude"));
    }

    #[test]
    fn default_phrase() {
        assert!(is_wake_phrase("Oye, Claude.", false, "Oye Claude"));
        assert!(is_wake_phrase("y digo oye cloud", false, "Oye Claude"));
        assert!(is_wake_phrase("Hey Claude, ¿qué tal?", true, "Oye Claude"));
        assert!(is_wake_phrase("Claude.", false, "Oye Claude"));
        assert!(!is_wake_phrase("Claude.", true, "Oye Claude"));
        assert!(!is_wake_phrase("le pregunté a Claude ayer por la tarde", false, "Oye Claude"));
    }

    #[test]
    fn custom_phrase() {
        assert!(is_wake_phrase("Hola, Jarvis.", false, "Hola Jarvis"));
        assert!(is_wake_phrase("eh bueno hola jarvi", false, "Hola Jarvis"));
        assert!(is_wake_phrase("hola yarvis", false, "Hola Jarvis"));
        assert!(!is_wake_phrase("hola cómo estás", false, "Hola Jarvis"));
        assert!(!is_wake_phrase("", false, "Hola Jarvis"));
    }

    #[test]
    fn stop_phrase_alone_is_not_a_wake() {
        // the short form ("Claude." alone) would take it; check() drops it
        assert!(is_wake_phrase("Listo Claude.", false, "Oye Claude"));
        assert!(strip_stop_phrase("Listo Claude.", "Listo Claude").is_some());
        assert!(strip_stop_phrase("Oye Claude", "Listo Claude").is_none());
    }

    #[test]
    fn stop_phrase() {
        assert_eq!(strip_stop_phrase("Arregla el bug. Listo, Claude.", "Listo Claude").as_deref(), Some("Arregla el bug."));
        assert_eq!(strip_stop_phrase("arregla el bug, listo cloud", "Listo Claude").as_deref(), Some("arregla el bug"));
        assert_eq!(strip_stop_phrase("Listo Claude.", "Listo Claude").as_deref(), Some(""));
        assert_eq!(strip_stop_phrase("Fix it. Done, Claude!", "Done Claude").as_deref(), Some("Fix it."));
        assert_eq!(strip_stop_phrase("listo claude ahora arregla el bug", "Listo Claude"), None);
        assert_eq!(strip_stop_phrase("arregla el bug", "Listo Claude"), None);
        assert_eq!(strip_stop_phrase("Listo Claude", ""), None);
        assert_eq!(strip_stop_phrase("Listoclaude.", "Listo Claude").as_deref(), Some(""));
        assert_eq!(strip_stop_phrase("pregúntale esto a Claude", "Listo Claude"), None);
        assert_eq!(strip_stop_phrase("dile eso a Claude.", "Listo Claude"), None);
        assert_eq!(strip_stop_phrase("le pregunté a Claude", "Listo Claude"), None);
        assert_eq!(strip_stop_phrase("hola Claude", "Listo Claude"), None);
    }

    /// Runs the real listener code over the streams of bench/corpus/wake.py
    /// (WAKE_CORPUS = its folder) and reports what it catches and costs.
    /// WAKE_STEP=N checks one in N of the bursts without the phrase.
    ///   cargo test --release -p claudetalk-dictation wake_bench -- --ignored --nocapture
    #[test]
    #[ignore = "needs the models, a GPU and the generated corpus"]
    fn live_wake_bench() {
        whisper_rs::install_logging_hooks();
        let dir = std::path::PathBuf::from(std::env::var("WAKE_CORPUS").expect("WAKE_CORPUS"));
        let step: usize = std::env::var("WAKE_STEP").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let csv = std::fs::read_to_string(dir.join("wake.csv")).unwrap();
        let marks: Vec<(&str, f32, f32)> = csv
            .lines()
            .map(|l| {
                let mut v = l.split(',');
                (v.next().unwrap(), v.next().unwrap().parse().unwrap(), v.next().unwrap().parse().unwrap())
            })
            .collect();
        let (transcriber, mut vad) = (Transcriber::new(), Vad::load());
        transcriber.hear(&vec![0.0; 16_000], "es").unwrap(); // load and compile first
        let (mut n, mut speech, mut busy, mut caught, mut wrong) = (0, 0.0, Duration::ZERO, 0, 0);
        for stream in ["alone", "order", "after_pause", "mid_talk", "over_call", "talk"] {
            let raw = std::fs::read(dir.join(format!("{stream}.wav"))).unwrap();
            let pcm: Vec<f32> = raw[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
            let mine: Vec<_> = marks.iter().filter(|m| m.0 == stream).collect();
            let mut hit = vec![false; mine.len()];
            let mut splitter = Splitter::new();
            for (i, block) in pcm.chunks_exact(audio::BLOCK).enumerate() {
                let Some((burst, _)) = splitter.push(block.to_vec(), MAX_WAKE_MARGIN, false) else { continue };
                let end = ((i + 1) * audio::BLOCK) as f32 / audio::SAMPLE_RATE as f32;
                let secs = burst.len() as f32 / audio::SAMPLE_RATE as f32;
                let over: Vec<usize> = (0..mine.len()).filter(|&k| end - secs < mine[k].2 && end > mine[k].1).collect();
                n += 1;
                if (over.is_empty() && n % step != 0) || !vad.has_speech(&burst) {
                    continue;
                }
                let t = Instant::now();
                let text = transcriber.hear(&burst, "es").unwrap();
                busy += t.elapsed();
                speech += secs;
                if is_wake_phrase(&text, false, DEFAULT_PHRASE) {
                    wrong += usize::from(over.is_empty());
                    over.iter().for_each(|&k| hit[k] = true);
                }
            }
            let got = hit.iter().filter(|h| **h).count();
            caught += got;
            println!("{stream}: {got}/{}", mine.len());
        }
        println!("caught {caught}/{}, {wrong} false, {:.0} s of speech checked in {:.1} s", marks.len(), speech, busy.as_secs_f32());
        assert!(caught * 100 >= marks.len() * 85 && wrong == 0);
    }

    #[test]
    fn ratio_like_difflib() {
        // difflib.SequenceMatcher(None, "hola yarvis", "hola jarvis").ratio()
        assert!((seq_ratio("hola yarvis", "hola jarvis") - 0.9090909).abs() < 1e-6);
        assert!((seq_ratio("abcd", "bcda") - 0.75).abs() < 1e-9);
        assert_eq!(seq_ratio("", "x"), 0.0);
    }
}
