# STT benchmark (phase C), 2026-09-26

Corpus: 20 Spanish dictation-style sentences with tech terms
(`corpus/sentences.txt`), 90.5 s of audio. The audio is synthesized with
five Edge voices (CO, MX, US) plus light noise by `corpus/to_wav.py`. The WAV
files are not committed. Every engine gets the same `initial_prompt` as the
daemon, greedy decoding and `language=es`. The machine is an RTX 5070 Ti
Laptop GPU.

| Engine | WER | Time per sentence (warm) | Peak VRAM |
|---|---|---|---|
| faster-whisper large-v3-turbo fp16, CUDA (v0.5 daemon) | 5.86 % | ~270 ms | ~2.1 GB |
| whisper-rs 0.16 large-v3-turbo **q8_0**, Vulkan | **5.44 %** | **~250 ms** | **1.38 GB** |
| whisper-rs 0.16 large-v3-turbo fp16, Vulkan | 5.44 % | ~245 ms | 2.10 GB |

**Decision: large-v3-turbo q8_0 on whisper.cpp with Vulkan.**
- It makes the same or fewer errors as today; the q8_0 and fp16 transcripts are identical word for word.
- It uses 35 % less VRAM.
- No CUDA runtime or wheels are needed.

The first use on a machine compiles the Vulkan pipelines, which took about
17 s once. The GPU driver caches them after that, so the daemon should warm up
at start (as v0.5 already does). The CUDA backend was not benchmarked: Vulkan
already beats the current engine, and CUDA would bring back the toolkit and
DLL problems.

Reproduce:

```
python corpus\to_wav.py        (needs edge-tts and PyAV; see the script)
native\build.cmd bench cargo build --release
C:\ctb\release\ct-bench.exe %LOCALAPPDATA%\claudeTalk\models\ggml-large-v3-turbo-q8_0.bin corpus
voice-input\.venv\Scripts\python native\bench\baseline.py native\bench\corpus
```

## RNNoise before Whisper (v0.9.0), 2026-11-06

`ct-bench ... --denoise` runs each file through nnnoiseless (RNNoise) the way
the daemon does with noise suppression on. Same model and corpus:
WER 5.44 % (13/239) without, **5.02 % (12/239)** with it. No regression.
On the author's laptop mic array, room noise (fans) went from median RMS
0.006 to 0.00003 (`audio::tests::live_denoise_levels`).

## The wake phrase's GPU use, 2026-12-31

`corpus/wake.py` builds 18 minutes of Spanish speech with 24 Edge voices and
120 "Oye Claude": alone, followed by an order, after a pause, in the middle of
talk, and over a voice call 12 dB below. The bursts are cut by the listener's
own code; GPU time is the process's `GPU Engine` counter.

| Per burst (2 s of speech on average) | GPU | Share of the GPU while talking nonstop | Caught | Caught, with noise |
|---|---|---|---|---|
| v1.0.2: 30 s window, language detected | 343 ms | 16 % | 102/120 | 88/120 (with flash attention) |
| fixed language | 172 ms | 8 % | | |
| + flash attention | 86 ms | 4 % | | |
| **+ 10 s window (`audio_ctx` 512)** | **36-49 ms** | **2 %** | **104-105/120** | **101/120** |
| `audio_ctx` 768 | 63 ms | 3 % | 108/120 | 102/120 |
| `audio_ctx` 384 | 45 ms | 2 % | 87/120 | |

No false wakes with 512 or 768 in all 472 bursts. Reusing the Whisper state
saves another 0.2 s per burst outside the GPU. Flash attention leaves
dictation as accurate as it was: WER 5.86 % (14/239) against 5.44 % (13/239)
on the 20 sentences, and 5.86 % against 6.28 % on all of them as one file.

```
python corpus/wake.py OUT        (edge-tts, PyAV, numpy)
WAKE_CORPUS=OUT cargo test --release -p claudetalk-dictation wake_bench -- --ignored --nocapture
```
