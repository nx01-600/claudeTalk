# claudeTalk behavior spec (v0.5.4 baseline)

This is the contract for the Rust port. The PowerShell and Python code of
v0.5.4 is the reference implementation. Every port PR is checked against this
file, and a behavior that changes on purpose is noted in the "Changes" section
at the end.

## 1. Plugin surface

### Hooks
- `Stop`: speak the end of the turn (see §7). Timeout 15 s.
- `SessionStart`: register the session and start dictation. Timeout 10 s.
- `UserPromptSubmit`: inject the talk mode rules (see §6). Timeout 10 s.
- A new prompt does NOT cut speech; answers queue up.

### MCP server `voice`
- stdio JSON-RPC, one message per line, UTF-8 without BOM.
- `initialize` echoes `params.protocolVersion` (default `2024-11-05`) and
  returns `capabilities: {tools: {}}` and
  `serverInfo: {name: "claudeTalk-voice", version}`.
- `ping` returns `{}`.
- `tools/list` returns one tool, `say(text)`:
  - Description: "Speak a short phrase out loud to the user (claudeTalk talk mode). Plays in the background and returns at once; several calls play in order. Use only while talk mode is on, with 1-2 natural spoken sentences: no code, paths, symbols or markdown."
  - Property `text`: "What to say, in the user's language."
  - `text` is required.
- `tools/call`:
  - Result content is `[{type:"text", text}]`, where `text` is `spoken` or
    "talk mode is off: nothing was spoken. Don't call say until the user turns talk mode on."
  - Unknown tool → error `-32602` "unknown tool: X".
- Error codes:
  - Unknown method with an id → `-32601` "method not found: X".
  - Notifications (no id) get no answer.
  - Exception → `-32603`.
- The Stop hook recognises the tool by the pattern `mcp__plugin_claudeTalk*__say`.

### Skill `talk` and commands
- Skill `talk` runs `toggle ACTION [SETTING] [VALUE]` (§1.1).
- `/voice` runs `toggle status`.
- `/dictation` ensures the daemon is running.

### 1.1 toggle actions
`on | off | toggle | status | stop | settings | set`. The shortcuts
`voice | rate | volume | silence <v>` are rewritten to `set`.

Setting names and values go through ConvertTo-Plain first: trim, lowercase,
NFD, and combining marks dropped.

| name (aliases) | key | values |
|---|---|---|
| voice, voz | tts_voice | prefix salom/gonzalo/dalia/jorge/elena/alonso, or `^[a-z]{2}-[A-Z]{2}-\w+Neural$`. Stored per session (see below). |
| rate, speed, velocidad | tts_rate | slow/lenta -15%, normal +0%, fast/rapida +20%, faster/"muy rapida" +40%, or `^[+-]\d{1,3}%$` |
| volume, volumen | tts_volume | number clamped 0..100, int |
| silence, silencio | silence_ms | seconds clamped 0.5..10, stored as `round(s*4)*250` |
| sensitivity, sensibilidad | sensitivity | 0..100 |
| glass, vidrio | glass | 0..100 |
| hotkey, keys, teclas, atajo | hotkey | VK list, split on `+` (see KeyCodes). f1-f12 map to 0x6F+n; a-z and 0-9 to their VK. At least 2 keys. |
| mic, microphone, microfono, input, entrada | input_device | `^(default\|predeterminado\|sistema\|system)` → "", else the first input device whose plain name contains the value |
| noise, ruido, noise_suppression | noise_suppression | bool |
| output, salida, speakers, altavoces, parlantes | output_device | like mic, over the output devices |
| sound, sonido | sound | bool |
| enter, auto_enter, send | auto_enter | bool |
| paste, paste_to, pegar | paste_to | `^auto` auto, `^(start\|inicial\|original)` start, `^(current\|actual)` current, `^(clip\|portapapeles\|copy\|copiar\|solo)` clipboard |
| wake, wake_word, oye | wake_word | bool |
| phrase, wake_phrase, frase | wake_phrase | whitespace collapsed, not empty, at most 40 chars |
| silence_stop, stop_on_silence, corte | stop_on_silence | bool |
| stop_word, frase_fin_on | stop_word | bool |
| stop_phrase, frase_fin | stop_phrase | like wake_phrase |
| spoken, speak_only_spoken, solo_voz | speak_only_spoken | bool |
| share, show_in_capture, capture | show_in_capture | bool |
| position, posicion | position | `^(bottom\|abajo)` → bottom, `^(top\|arriba)` → top |
| drag, remember_drag, arrastre | remember_drag | bool |
| language, idioma | language | `^(es\|span\|espa)` es, `^(en\|engl\|ingl)` en, `^auto` auto |
| theme, tema | — | always an error: "there is no theme setting any more: the overlay is always dark glass." |

Parsing rules:
- **Bool:** `^(on|true|yes|si|1|activ|encend|prend)` → true,
  `^(off|false|no|0|desactiv|apag)` → false, anything else is an error
  "'v' is not on/off.".
- **Numbers:** `,` becomes `.` and `%` is removed before parsing
  (invariant culture); failure → "'v' is not a number.".
- **KeyCodes:**
  - ctrl/control 0x11, shift 0x10, alt 0x12, win/windows 0x5B;
  - lctrl 0xA2, rctrl 0xA3, lshift 0xA0, rshift 0xA1, lalt 0xA4, ralt/altgr 0xA5, lwin 0x5B, rwin 0x5C;
  - space/espacio 0x20, tab 09, enter 0D, esc 1B, backspace 08, capslock 14;
  - insert 2D, delete 2E, home 24, end 23, pageup 21, pagedown 22;
  - left 25, up 26, right 27, down 28, menu 5D.

Output text (stdout, UTF-8). Every message is prefixed `claudeTalk:`, and
errors exit 1.
- `set`: "claudeTalk: <desc>. Applied now."
  - For a voice with a session: "claudeTalk: voice X for this session.[ Another session already talks with that voice.] Applied now."
  - Setting a voice stores it on the session. When the session followed the
    gear voice, or no other session is talking, it also writes `tts_voice` to
    the gear.
- `settings`: prints each key, then `= <compact json>`, then the help text.
- `stop`: stops only this session's speech.
- Without a session id, `on/off/toggle/status` fail with "can't tell which Claude Code session this is (run it from inside Claude Code)." and exit 1.
- `on`, with its own voice: "talk mode ON for this session with its OWN voice: N (code). Other sessions are talking with: a, b. Announce the voice (see the skill)."
- `on`, otherwise: "talk mode ON for this session (voice: N). Claude talks to you until you run /talk again."
- `off`: disables the session, stops its speech, "talk mode OFF for this session (silence)."
- `status`: "talk mode ON|OFF in this session | voice: N (code) | speed: R | other sessions talking: K"

## 2. State and IPC (these contracts must not change)

| Path | Format / notes |
|---|---|
| `%APPDATA%\claudeTalk\dictation.json` | Gear settings. Read utf-8 with the BOM tolerated; written atomically (temp + rename) without a BOM. Keys and defaults below. |
| `%APPDATA%\claudeTalk\sessions\<sid>.json` | `{enabled, voice, follows_default, updated}`. The sid is sanitised with `[^\w-]` replaced by `_`. Files untouched for 30 days are pruned on register. |
| `%APPDATA%\claudeTalk\live.json` | `{"<claude pid>": "<sid>"}`. Dead PIDs (not a live `claude` process) are dropped on every rewrite. |
| `%APPDATA%\claudeTalk\sessions.txt` | One interactive claude.exe PID per line. Appended by SessionStart, pruned by the daemon. |
| `%APPDATA%\claudeTalk\persistent.flag` | Manual launch: the watchdog never quits. |
| `%APPDATA%\claudeTalk\talk-active.flag` | Contains an ISO date. Exists while any live session has talk mode on. The wake listener runs only while it exists. |
| `%APPDATA%\claudeTalk\ducking.flag` | Exists while a recording runs. A phrase that starts while it exists gets its rate reduced by 15 points, floor -50%. |
| `%TEMP%\claudetalk_queue\<UTC ticks D20>.json` | `{text, voice, rate, volume, edge, ffplay, session}`. Played in name order. |
| `%TEMP%\claudetalk_player.pid` | Bare PID of the process playing right now. Exists only while a phrase plays. wake.py reads it. |
| `%TEMP%\claudetalk_player.session` | sid of the phrase playing right now |
| `%TEMP%\claudetalk.log`, `%TEMP%\claudetalk-dictation.log` | Diagnostics |
| Mutex `Local\claudetalk_sessions` | Wait 3 s; an abandoned mutex counts as owned |
| Mutex `Local\claudetalk_speaker` | Single queue drainer. Wait 0; if not owned, exit. Re-check the queue after releasing it. |
| Mutex `Local\claudeTalk-dictation` | Single daemon instance |
| Spoken mark | `🎙️ ` (U+1F399 U+FE0F, then a space) at the start of a dictated prompt. Detection: after TrimStart, the prompt starts with the U+1F399 surrogate pair. |
| Env | `CLAUDETALK_SESSION_ID` beats every other session source (tests) and also turns the talk flag on. Also used: `CLAUDE_PROJECT_DIR`, `CLAUDE_PLUGIN_ROOT`. |
| `.claude/claudetalk.local.md` | Found by walking up from cwd, else `CLAUDE_PROJECT_DIR`, else cwd. Key `skip_code` (default true), read with regex ``(?m)^\s*KEY\s*:\s*"?([^"\r\n]+?)"?\s*$``. |

`dictation.json` defaults:
- `hotkey [0x11,0x10,0x20]`, `silence_ms 2000`, `stop_on_silence true`, `sensitivity 50`
- `stop_word true`, `stop_phrase` = the pack's (`"Listo Claude"`, `"Done Claude"`)
  (legacy low/medium/high = 25/50/75)
- `sound true`, `auto_enter false`, `paste_to "auto"`
- `wake_word false`, `wake_phrase "Oye Claude"`, `speak_only_spoken false`
- `glass 60`, `position "bottom"`, `remember_drag false`, `drag_pos null`, `show_in_capture false`
- `language "es"`
- `tts_voice "es-CO-GonzaloNeural"`, `tts_rate "+0%"`, `tts_volume 100`
- `input_device ""`, `output_device ""` (device names; "" = system default), `noise_suppression true`

Hook payload fields that are read: `session_id`, `cwd`, `transcript_path`,
`last_assistant_message`, `prompt`, `source`. Stdin is raw UTF-8.

## 3. Sessions and voices

- **Voice pool, in order:** Gonzalo CO, Salomé CO, Jorge MX, Dalia MX, Alonso US, Elena AR. Display names come from the same list.
- **Finding claude.exe:** walk up the parent chain, at most 12 steps, to the
  first `claude.exe`. SessionStart ignores headless sessions: command lines
  matching `--output-format`, `(^|\s)-p(\s|$)` or `--print`.
- **Session id resolution:** env override, then payload sid, then
  `live.json[claude pid]`.
- **Register, under the lock:**
  - If this claude.exe already mapped to another sid and the new sid has no
    file, copy the old state when it was enabled or had a voice. This covers
    /clear and /resume.
  - Map pid → sid, then prune old session files.
- **Effective voice:** the gear voice when `follows_default` is set or no voice is stored; otherwise the stored voice.
- **Enable, under the lock.** `others` = the effective voices of the other
  live, enabled sessions. Choose the voice in this order:
  1. The session's own voice, if it has one and it is not taken.
  2. Otherwise the gear default, if it is free; set follows_default.
  3. Otherwise the first free voice in the pool.
  4. Otherwise the least used pool voice.

  Then:
  - follows_default is false whenever voice ≠ default.
  - Set enabled, save, update the flag.
  - Return `own = voice ≠ default && others non-empty`.
- **Update flag:** if any live session is enabled (or the env override
  session is), write talk-active.flag; otherwise delete it.

## 4. Speech queue and playback

- **Add-Speech:**
  - Nothing for empty or whitespace-only text.
  - Write the item JSON (no BOM) and make sure a drainer runs.
  - The item snapshots voice, rate and volume when it is queued.
- **Drainer, per item in name order:**
  1. Apply the ducking rate.
  2. Clamp volume to 0..100.
  3. If the item file vanished (Stop), skip it.
  4. Write the pid and session files, then play it.
  5. Remove the pid and session files, and delete the item.
- **Stop-Speech(sid):**
  - Delete the queue items of that sid, plus unparsable ones. With no sid,
    delete all items.
  - If a sid is given and the playing session differs, stop here.
  - Otherwise cut the current playback. Never kill an unrelated process that
    reused the PID.
- **Previews** from the gear panel call Stop-Speech with no sid, then queue
  the sample with no session. Samples:
  - "Hola, así sueno cuando te hablo." (voice or speed changed);
  - "Hola, este es el volumen de mi voz." (volume slider released).

## 5. Transcript reading (Stop hook)

- **Test-IsPrompt:** `type=="user"`, not `isMeta`, not `isSidechain`, and
  content that is a string or an array without a `tool_result` block.
- **Read-Turn:**
  - Walk the lines from the end, skipping blank or unparsable ones.
  - Stop at the first prompt.
  - Skip sidechain entries.
  - Collect assistant messages (`message.role == "assistant"`) in order.
- **Prompt text:** the string itself, or the array's `text` blocks joined with `\n`.
- **Blocks, forward:**
  - `say` tool_use → spoke=true, workAfterSay=false, textAfter="".
  - Other tool_use → workAfterSay=true, textAfter="".
  - Text block with text → textAfter += text + "\n".
- **Race guard:**
  - `last = trim(last_assistant_message)`; `probe` = its first 40 chars.
  - Retry up to 12 times at 150 ms until textAfter contains probe. With no
    probe, until spoke or any text.
  - If the probe is still missing: textAfter = last, workAfterSay = false.
- **Decision:**
  - If onlySpoken is on and the prompt was not spoken: exit.
  - `clean = ConvertTo-Speech(textAfter)`; if empty, exit.
  - `fits = len(clean) ≤ 400 && textAfter has no "```"`.
  - fits → speak clean.
  - Else if `!spoke || workAfterSay` → speak "Te dejé la respuesta en pantalla.".
- **ConvertTo-Speech,** in order:
  1. Code fences: `(?s)```.*?```` becomes a space (skipCode), or all ``` marks are removed.
  2. `` `x` `` → x.
  3. `!?\[t\]\(u\)` → t.
  4. `(?m)^\s{0,3}#{1,6}\s*` removed.
  5. `(?m)^\s*>\s?` removed.
  6. `(?m)^\s*[-*+]\s+` removed.
  7. `(?m)^\s*[-*_]{3,}\s*$` removed.
  8. `(?m)^\s*\|.*\|\s*$` removed.
  9. `(?<!\w)[*_]{1,3}|[*_]{1,3}(?!\w)` removed.
  10. Stray backticks removed.
  11. `[ \t]+` → one space.
  12. `(\r?\n){2,}` → ". ".
  13. Trim.

  Note: .NET `\w` and `\s` are Unicode-aware.

## 6. UserPromptSubmit context

- Resolve the sid. If it is not a value in live.json (and there is no env
  override), register it.
- If talk mode is disabled: no output.
- Otherwise write talk-active.flag.
- If onlySpoken is on and the prompt was typed, output the typed-only paragraph.
- Otherwise output the rules block, plus the microphone-mark bullet when the prompt was spoken.
- Output shape: `{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":…}}`.

## 7. SessionStart

1. Find the interactive claude.exe; exit if there is none or it is headless.
2. Register the session and update the flag.
3. Append the PID to sessions.txt if it is not there.
4. Start the dictation daemon in `--auto` mode if it is installed and not running.

## 8-10. Dictation daemon, wake, overlay

The full detail (audio thresholds, the wake regex and fuzzy matching, inject
tricks, overlay geometry, timings and easings, panel widgets, tray) lives in
the reference sources:
- `voice-input/audio.py`, `wake.py`, `inject.py`, `overlay.py`, `daemon_cli.py`, `config.py`;
- the numbers are summarised in `native/SPEC-dictation.md`, written when the
  daemon port starts.

Fragile details that must survive:
- **The overlay never takes focus.**
  - The paste target is the HWND captured when recording starts.
  - The paste happens only if that window is still in front; otherwise the
    text stays on the clipboard.
  - The text is always left on the clipboard.
- **Routing:** a wake-phrase dictation, or a dictation started from the
  desktop or taskbar, goes to the last Claude session:
  - The last session is tracked by (hwnd, topic, pid).
  - Preferred path: console input injection.
  - Fallback: an invisible alpha-0 window, then Ctrl+Tab through the tabs.
- **`SendInput`** needs a 40-byte `INPUT` struct on x64. A return value below 4 means UIPI is blocking it.
- **Wait for modifiers:** before pasting, wait up to 1 s for Shift, Alt and Win to be released.
- **Strict wake mode** while Claude talks and for 0.8 s after.
- **P75 speech level:** coughs don't mute later speech.
- **Noise floor** is the quietest block of the last 1.5 s after a 450 ms warm-up, not the mean of the first 300 ms (see below).

## Changes on purpose (Rust port)

- **Talk rules (tokens):** the full rules go on the first talk prompt of a
  session, after SessionStart with source compact, clear or resume, and every
  8th prompt. The other prompts get a one-line reminder.
- **The Stop hook drops its fixed 300 ms sleep.** The retry loop covers the race.
- **Speech plays in-process** (native Edge TTS and rodio). edge-tts and ffplay
  are no longer needed. The `edge_tts_path` and `ffplay_path` keys are ignored.
- **Panel "Turn off dictation"** also deletes `persistent.flag`, like the tray does.
- **`transcribe` is serialised** (it could overlap wake and dictation before).
- **Rolling noise floor (v0.8.7):** the recorder's floor was the mean of the
  first 300 ms. A mic warming up reads near zero there, so steady room noise
  stayed above the threshold and the recording never stopped on silence. The
  floor is now the quietest 30 ms block of the last 1.5 s, and the first
  450 ms (warm-up) are recorded but not judged.
- **Dictation daemon (v0.7):**
  - Whisper large-v3-turbo q8_0 on whisper.cpp with Vulkan, instead of
    faster-whisper fp16 on CUDA. It makes fewer errors on the test set; see
    `bench/RESULTS.md`.
  - Silero VAD decides which wake bursts are a voice. It does not trim
    silence before Whisper as faster-whisper's vad_filter did: whisper-rs
    calls `whisper_full_with_state`, which ignores the VAD parameters.
  - The chord is detected from raw input events instead of polling every 15
    ms. The same GetAsyncKeyState edge logic decides.
  - The glass re-blurs only when the capture changed. The panels repaint
    only while they animate.
  - Ducking and "Claude is talking" are named events
    (`Local\claudetalk_ducking`, `Local\claudetalk_speaking`), and the
    speaker ramps its own volume. `ducking.flag` is still written.
  - Settings keys the daemon doesn't know are kept when it saves.
  - Launching the exe by hand (no `--auto`) writes `persistent.flag`, as
    dictation.vbs did.
  - The drag spot is stored in physical pixels, where v0.5 stored Qt's
    logical pixels.
  - The pill's hover cursors are the system hand and move cursors, not
    Qt's open and closed hands.
- **Cleanup (v0.7):**
  - `claudetalk cleanup [--yes]` removes older versions' leftovers: the Python
    environment, old scripts, faster-whisper's model, unused model files and
    old cached plugin copies. It also repoints stale shortcuts.
  - While leftovers exist, the SessionStart hook outputs `additionalContext`
    asking Claude to offer the cleanup. It costs no tokens once they're gone.
- **Distribution (v0.7):**
  - `claudetalk-dictation.exe` is not in git. `claudetalk.exe` downloads it
    from the GitHub release of its own version into
    `%LOCALAPPDATA%\claudeTalk\bin\<version>\`. It does this in a detached
    `fetch-dictation --start`, so the hook returns at once.
  - A copy next to `claudetalk.exe` wins over the download.
  - The daemon finds `claudetalk.exe` through
    `%APPDATA%\claudeTalk\claudetalk-path.txt`, which every SessionStart
    rewrites.
- **v0.7.1:**
  - `%TEMP%\claudetalk-dictation.log` is emptied when a daemon instance
    starts, and never holds transcribed text: `[wake] heard N words` and
    `[text] N words` replace the quoted text.
  - Every HTTP download goes through `ct_core::http::agent()` (NativeTls).
  - `cleanup` skips a path already listed (compared after canonicalizing).
  - Detached children don't inherit the spawner's std handles.
- **v0.8 (languages):**
  - `lang` in dictation.json is claudeTalk's language; `language` stays the
    dictation's (the same code, or `auto`). Without `lang`, the language is
    `language` when it's a code, else Windows' UI language (es/en), else en.
  - Voices, the voice pool for parallel sessions, the default wake phrase,
    the spoken samples, `left_on_screen`, Whisper's prompt and the panel text
    come from the language pack (`ct_core::lang`), not constants. Packs for
    other languages live in `%APPDATA%\claudeTalk\lang\<code>.json`.
  - `toggle set language X` applies a pack (exit 3 with instructions when
    there is none); new actions `toggle template CODE`, `toggle pack FILE`;
    new command `claudetalk voices CODE`; new setting `dictation auto|same`.
  - The talk rules name the configured language instead of "usually Spanish".
  - "Hey Claude" uses the same tuned matching as "Oye Claude".
- **v0.8 (talking pill):** the daemon polls every 150 ms (`wake::claude_is_talking`:
  the speaking event or a non-empty queue) while `speaking_indicator` (default
  true) is on. It shows a second glass window (`ui/talk.rs`) while Claude
  talks and hides it 700 ms after the last sign of speech. Its X runs `queue::stop(None)` and ignores
  speech for 900 ms. Placed at the dictation pill's center, or `GAP` to its
  left while the dictation pill is up; it glides between the two.
- **v0.8.1 (player):**
  - `ct_core::voice_link` (`Local\claudetalk_voice_link`, shared memory):
    `level` (0..1, written by the speaker's `Meter` source every ~25 ms as
    samples play), `paused` (the speaker pauses/resumes its player),
    `volume` + `volume_seq` (applied to the phrase playing).
  - The capsule's X and skip both cut only the phrase playing
    (`queue::signal_cut`) and unpause; `queue::stop` also unpauses.
  - The daemon's 150 ms poll heals a dead player: a dead pid in
    `claudetalk_player.pid` resets the speaking event and the player files;
    a non-empty queue with no speaker for 1.5 s starts `claudetalk speaker`
    (null stdio, detached).
  - Frames: `ui::pacer` thread, 16.667 ms, one message in flight at most.
    Live glass: `LIVE_MS` 45, one window per tick in turn.
  - `CLAUDETALK_NS` suffixes every kernel object name (`lock::named`); with
    it set, `Local\claudetalk_test_record` toggles a fake recording pill.
- **v0.8.2:** `audio::Resampler` uses a polyphase table (256 phases, the
  same Blackman-windowed sinc, rows normalized) instead of evaluating the
  kernel per tap; the history starts with K zeros instead of 32.
- **v0.8.3:** `stt::pick_gpu` passes whisper.cpp the `gpu_device` of the
  first discrete GPU (ggml device type GPU, counted among GPUs and iGPUs as
  whisper.cpp does), 0 when there is none. whisper.cpp's default 0 is the
  first Vulkan device, which on a hybrid laptop is the iGPU.
- **v0.8.3:** while a recording runs, `hotkey::EscapeGrab` registers Escape
  as a system hotkey (`RegisterHotKey`, worker thread) so the cancelling
  Escape is not delivered to the foreground window; it is released right
  after the recording.
- **v0.8.5:** the talk rules ask for a content summary before long answers
  and forbid "it's on screen" pointers; the Stop hook, for a long answer with
  no say, speaks its first whole sentences that fit `MAX_SPOKEN_CHARS`
  (`left_on_screen` only when none fits).
- **v0.8.6:** `ct_core::is_spoken` skips leading `<pasted_content ...>` tags before looking for the microphone mark (Claude Code wraps long pastes), in the prompt hook and in the Stop hook transcript read. The spoken rule says pasted_content is the user's own request.
- **v0.8.7:** the Enter of "send with Enter" waits `base + 1 ms per 8 characters` (max +800 ms) after the paste/typing, and is skipped (logged) when the foreground window is no longer the target. Failed Enters are logged.
- **v0.8.7 (routing):** `Tracked.pid` is cleared on every tab change; at dictation start a Claude tab in front replaces the tracked one; `console_pid` / `type_into_console` return nothing for a title shared by several sessions, and a wake paste to a non-front shared title is refused (text stays on the clipboard). SessionStart re-picks the voice of a session that is still enabled.
- **v0.8.7 (status line):** `claudetalk statusline` renders the user's previous status line (saved in `statusline-wrapped.txt`) plus a green `Talk` when the session is enabled; `toggle statusline on|off` edits `settings.json` (backup `settings.json.claudetalk.bak`); SessionStart rewrites the command when the plugin folder changes and asks Claude once (flag `statusline-asked`) to offer it.
- **v0.8.7 (review):** `paste_if_focus_unchanged` also checks the tab title before pasting; a failed clipboard write aborts the paste; headless claude.exe are skipped when listing consoles; `prune_old_sessions` skips live sessions.
- **v0.8.7 (hardening):** `Tracked.pid` is (pid, process start time); a tracked window needs >=1 console with its title (else ignored, `REJECTED` cache); the speaker re-checks the queue after arming the change notification and the item file after writing the pid file; the daemon refreshes `talk-active.flag` every 5 s from the live sessions.
- **v0.8.7 (voice):** Sec-MS-GEC v2 (`edge_drm.rs`, port of edge-tts 7.3 `generate_sec_ms_gec_v2`) with `Sec-MS-GEC-Version=2-<edge_version>`; a 403 stores the server `Date` skew and `synthesize` retries once.
- **v0.9.0 (devices):** `input_device` / `output_device` hold a device name from the gear panel's menus ("" = system default). `Mic::open` and `ct_core::audio_out::open_sink` (speaker, chime) look the name up and fall back to the default device when it is missing. The wake listener reopens the mic when `input_device` changes; the speaker reopens its sink when `output_device` differs from the one it opened.
- **v0.9.0 (names):** device names are the Windows FriendlyName ("Microphone Array (Intel® ...)"): cpal 0.18's description name, and in cpal 0.17 (rodio) the description's first extended line (`ct_core::audio_out::friendly_name`).
- **v0.9.0 (noise):** with `noise_suppression` on (default), `audio::Chain` resamples the mic to 48 kHz, runs nnnoiseless (RNNoise, 480-sample frames, i16 scale) and resamples to 16 kHz; off, it resamples straight to 16 kHz. `audio::MIN_FLOOR` (record and wake floors) is 3e-4, up from 1e-4: RNNoise leaves a quiet room at ~3e-5 RMS. Corpus WER 5.44 % → 5.02 % (bench `--denoise`).
- **v0.9.0 (hints):** both panels end with a hint area (`HINT_H` 40) that shows what the pointed row does (`panel::hint`, by setting key; default "Point at a setting to see what it does."). The hints are UI_TEXT entries. Spanish labels: "Efecto vidrio", "Pausa para terminar", "Hablar solo si dicto", "Botón para callar a Claude"; "System default" is "Predeterminado".
- **v1.0.0 (stop modes):** `record_until_silence` takes `control` (Go / End / Cancel) and `on_pause`. A second hotkey tap is `End`: the recording stops and is transcribed and sent (before, it was discarded like Esc). With `stop_on_silence` off, silence never ends it (still `MAX_RECORDING_S`, and the wake start timeout). After >= 400 ms of speech, a 600 ms pause hands the last 3 s to `on_pause`, which transcribes it and ends the recording when `wake::strip_stop_phrase` finds `stop_phrase` (only with `stop_word` on) at the end (last N or N-1 words, 75 % similar). The phrase is stripped from the final text too. A recording with < 100 ms of speech returns Cancelled (keys tapped twice in silence). The wake listener ignores a burst that ends with the stop phrase. The mic channel holds 500 blocks (15 s, was 100) so a slow stop-phrase check drops no audio. Packs have `stop_phrase` (serde default ""); switching language swaps a stock stop phrase like the wake phrase.
- **v1.0.1 (smooth bars):** `on_pause` runs on a scoped thread; the recording loop keeps reading blocks and posting levels while it transcribes (inline, it froze the pill's bars at every pause, then the backlog made them jump). On a hit the recording is truncated to its length when the check was asked, so the result matches the inline check. A new pause waits for a check still running; when the loop ends another way (keys, cap, mic) a running check is still awaited and honored. `CLAUDETALK_PERF` also logs `gap`, the time between animation frames.
- **v1.0.2 (paste_to):** where a keyboard dictation goes. `auto` (default) is the old behavior: paste only if the start window (and tab) is still in front, else the clipboard. `start`: a Claude Code tab goes through `paste_into_window` (console first, no focus change); any other window is brought back with `focus`, pasted, and the focus returns to where the user is; a closed window means clipboard. `current`: pastes into the window in front when the text is ready (the desktop, taskbar or claudeTalk's own panel take nothing: clipboard). `clipboard`: never pastes; the pill shows the amber clipboard. The spoken mark follows the destination window. The wake phrase ignores the setting; a keyboard dictation started on the desktop still goes to the last Claude session with `auto` and `start`. Start mode passes the tracked pid when the tracked tab is the start window; after a `start` paste it waits `ENTER_DELAY` before giving the focus back. Gear panel row "Paste in" (Auto / Start / Current / Copy).
- **Unreleased (refraction):** `glassify` returns a `Backdrop`: the frosted copy (as before) and an almost raw one. `glass::slab` draws the frosted middle, and in a bevel of min(20 px, 30 % of the short side, the radius) samples the raw copy further in, along the edge's normal, with a quarter-circle profile; red and blue bend 3 % less and more. The drop shadow comes from the distance to the edge instead of 13 stacked fills. Finished slabs are cached in the `Backdrop`, two at most (capsule and volume slider).
- **Unreleased (wake GPU use):** a wake burst goes through `Transcriber::hear`: `audio_ctx` 512 (10 s of encoder window, not 30) and a fixed language, `Shared::phrase_language` (the dictation language, or claudeTalk's own when that is `auto`; detecting costs a second encoder pass). The stop phrase check uses the fixed language too, but the full window: with 512 it missed 2 of 24 voices. Flash attention is on for every transcription. The Whisper state is kept between calls, freed after 60 s without use, and made anew after an error or before a dictation that detects its language right after a `hear`.
- **Unreleased (cheaper idle):** `procs::Snapshot` lists the processes only when something needs the list (`procs`, `claude_ancestor`); `is_claude` asks about that one PID, and falls back to the list when its file has another name (Claude Code renames the running `claude.exe` to update itself). `set_talk_flag(true)` leaves an existing flag alone, so its date is when talk mode came on, not the last refresh.
