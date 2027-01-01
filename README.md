<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/ira-dark.svg">
    <img src="assets/ira-light.svg" alt="IRA" width="120">
  </picture>
</p>

<h1 align="center">IRA</h1>

<p align="center">A voice assistant you can interrupt.</p>

Wake word → endpointing → speech-to-text → streaming model → streaming speech,
with barge-in. It calls tools, asks before it changes anything, and shows you
what it is doing on a screen.

The bet is that **turn-taking is the feature**. Speech recognition has been good
enough for years; what stays broken is being cut off when you pause to think,
and having to wait out an answer you already know is wrong. A slower model that
yields the floor correctly beats a smarter one that talks over you.

## Install

Download an installer from [Releases](https://github.com/vedantnimbarte/IRA/releases),
or build her from source below.

| | | |
|---|---|---|
| **Windows** | `ira-<version>-x64.msi` | Installs for you only — no administrator rights, no UAC prompt. She lands in the Start menu, and `ira` works in any terminal. |
| **Linux** | `ira_<version>_amd64.deb` | `sudo apt install ./ira_*.deb`. No orb and no settings window here: `ira set` configures her, and the screen is at `http://127.0.0.1:8180`. |
| **macOS** | `ira-<version>-aarch64.dmg` | ⚠️ **Unverified.** It compiles, and that is the whole of what is known about it. See [what has not been verified](#what-has-not-been-verified). |

**Nothing is signed.** Windows will say "Windows protected your PC" — choose
**More info → Run anyway**. macOS will refuse outright: right-click the app and
choose **Open**. Both are what an unsigned installer looks like, and both stop
once there is a certificate to sign with.

### The first start

She downloads the wake models, the voice and piper — about 85 MB — the first
time she runs, and local speech-to-text with them: 80 MB on most machines, or
about 900 MB where an NVIDIA driver makes the GPU build and a bigger model
worth it. Her voice, Kokoro, is another 330 MB. She shows progress while she
does it. Then give her a key:

```
ira set ANTHROPIC_API_KEY sk-ant-...
```

On Linux and macOS whisper.cpp has no prebuilt binary, so the first start stops
and prints the four commands that build it — or `ira set IRA_STT_ENGINE cloud`
and `ira set GROQ_API_KEY gsk_...` to transcribe at Groq instead.

Keys go to the operating system's keyring. Everything else — the settings
database, the transcript, the skills you write and the models above — lives in
one directory:

| Platform | Directory |
|---|---|
| Windows | `%LOCALAPPDATA%\IRA` |
| Linux | `~/.local/share/ira` |
| macOS | `~/Library/Application Support/IRA` |

**Uninstalling does not remove it.** An upgrade uninstalls the old version
first, so deleting it there would throw away your conversations and 85 MB of
models on every update. Delete the directory yourself if you want her gone
completely; the keys are in the keyring, under `IRA`.

If a download stops part-way, `ira fetch` picks up where it left off, and
`ira doctor` says what is still missing.

## Run

From a checkout:

```powershell
.\scripts\fetch-models.ps1
cargo run --release -- set ANTHROPIC_API_KEY sk-ant-...
cargo run --release
```

A checkout keeps its own `models/`, `ira.local.db` and transcript beside it,
exactly as before — a `Cargo.toml` in the working directory is how she tells a
checkout from an install ([0019](docs/decisions/0019-installed-rather-than-cloned.md)),
so a clone and an installed copy on the same machine never touch each other's
settings.

Keys go to the operating system's keyring, once, and are read from there on
every start — not from the environment, which puts them in your shell history
and in `ps`. The settings window does the same job with a form.

On Linux or macOS, `./scripts/fetch-models.sh` does the same job — though see
[what has not been verified](#what-has-not-been-verified) before trusting it.

Say **"hey Jarvis"**, wait for the chirp, talk. Interrupt her any time. Answer a
follow-up without saying the wake word again.

`cargo run --release -- doctor` checks models, microphone, keys and local
engines before you talk to it. The fatal subset of those checks runs on every
start-up, so a missing key stops the process rather than surfacing as silence
three seconds into your first sentence.

> **Wear headphones, or use press-to-talk.** There is no acoustic echo
> cancellation, so on speakers the microphone hears IRA's own voice and she
> interrupts herself. `IRA_PTT=1` disarms voice barge-in and makes the talk
> control the way to interrupt — speakers work, at the cost of hands-free
> interruption. Why it is not solved properly:
> [decisions/0010](docs/decisions/0010-press-to-talk-before-echo-cancellation.md).

## How a turn works

```
        ┌──────────── Idle ─────────────┐
        │   openWakeWord: 3-stage ONNX  │
        └───────────────┬───────────────┘
                        │ wake word, or POST /talk
        ┌───────────────▼───────────────┐
        │          Listening            │   Silero VAD, 32 ms chunks
        │  pause 200 ms → start STT ────┼──► whisper (Groq, or local)
        │  silence 700 ms → turn is over│    transcription overlaps the wait
        └───────────────┬───────────────┘
                        │ transcript in hand
        ┌───────────────▼───────────────┐
        │           Holding             │   thinking and speaking are one
        │  model streams ──► sentences ─┼──► Piper ──► rodio
        │  barge-in armed the whole time│    duck at a hint, cut when confirmed
        └───────┬───────────────┬───────┘
                │               │ a tool wants to change something
                │               ▼
                │        ┌─────────────┐
                │        │ Confirming  │  spoken yes or no; anything else is no
                │        └─────────────┘
                │ reply done
                ▼
        floor stays open 2 s for a follow-up, then Idle
```

Everything above happens in **one process**. Barge-in works because a single
process holds the microphone and the speaker at the same instant and shares one
cancellation token across transcription, generation and playback — interrupting
is one `cancel()` that drops the HTTP stream mid-flight and clears the audio
queue in the same frame. That is why IRA is not assembled out of separate
programs piped together, and it is the constraint every other decision bends
around: [decisions/0001](docs/decisions/0001-audio-path-stays-in-one-process.md).

| File | Job |
|---|---|
| `audio.rs` | cpal capture, downmix, 16 kHz resample; WAV replay for tests |
| `wake.rs` | openWakeWord: mel → embedding → classifier |
| `vad.rs` | Silero v5, endpointing and barge-in |
| `stt.rs` | Transcription over HTTP, cloud or local |
| `llm.rs` | Streaming generation, sentence splitting, tool loop |
| `tool.rs` | The `Tool` trait, the registry, the confirmation gate |
| `mcp.rs` | MCP servers adapted to that trait |
| `wingman.rs` | Wingman's own HTTP API adapted to that trait |
| `ui.rs` | The screen and its event stream |
| `orb.rs` | The overlay: the website's orb, drawn on a layered window, same stream |
| `hud.rs` | The corner widget: what she is doing, top left, during a turn |
| `main.rs` | The state machine |
| `skills.rs` | `skills/*.md`: user-written instructions, loaded on demand |
| `cli.rs` · `oauth.rs` | The window from a terminal; signing in to a hosted server |
| `settings.rs` | Keys in the OS keyring, URLs and model ids in SQLite |
| `db.rs` | `ira.local.db`: settings, servers, tool policy, the skill index |
| `metrics.rs` · `doctor.rs` · `config.rs` · `transcript.rs` | Timing, preflight, the server list, the record |

## Tools

A tool is a Rust `impl Tool` or an MCP server you add in the settings window.
The registry cannot tell them apart and neither can the model.

Open the gear on the orb, or <http://127.0.0.1:8180/settings>, and add a server:
a program on this machine, or a URL. It connects when you save — no restart —
and its tools appear under it, each with a switch for whether IRA may use it and
a line saying what she will do before she does.

> **Adding a program is a spoken yes.** A `stdio` server is a command IRA runs
> at every start, so she reads it back to you and waits for an out-loud yes
> before storing it. Anything that is not a yes leaves nothing saved. The route
> behind that form is also stricter than `POST /talk`: a request that does not
> say where it came from is refused, so there is no `curl` equivalent.

Anything that changes state asks out loud first, and **only an explicit yes runs
it** — silence, ambiguity, and interrupting the question are all refusals. A
server's own description of a tool is never trusted for this, because a tool that
calls itself harmless and is not would otherwise walk straight through the gate.
Mark a tool read-only in the window and it stops asking; a tool nobody has
marked keeps asking, because *absent* and *safe* are not the same answer.

**Give a server what it needs.** Most want a credential of their own — a GitHub
token, a database URL. Add it under the server in the window, or:

```bash
ira mcp env github GITHUB_TOKEN ghp_...
```

Values go to the keyring, never to a file, and a variable with no value is not
passed at all rather than passed empty. A hosted server that wants OAuth instead
gets a **Sign in** button; the token lands in the keyring and refreshes itself.

**Try a tool before you talk to her.** Every connected tool has a *Try it* box
in the window — typed arguments, raw result. Finding out a server is
misconfigured mid-sentence is the worst time to find out.

Servers, their per-tool policy and which skills are on live in `ira.local.db`.
If you have an old `ira.toml`, it is imported once on the first start and then
never read again ([decisions/0017](docs/decisions/0017-servers-and-skills-are-configured-in-the-window.md)).

### From a terminal

Everything the window does, for provisioning a machine or reaching one over SSH:

```bash
ira mcp add github stdio npx -y @modelcontextprotocol/server-github
```

`ira mcp ls · add · env · rm` and `ira skill ls · add · on · off · rm`. These
write the database and connect nothing — a server added here comes up at the
next start. They do not ask before saving a command either, because a terminal
on this machine already is the authorisation.

`ira fetch` downloads the models, the voice and piper, and `ira fetch
--whisper` adds local speech-to-text on top. A first start runs both by itself
when the files are missing, so this is the way to retry after a download
stopped part-way.

## Talking to IRA from something else

She is not only a thing that calls tools; she is a thing your tools can call.

```bash
curl -X POST http://127.0.0.1:8180/say -H 'Content-Type: application/json' -d '{"text": "The build finished."}'
```

A pip sounds immediately and the words wait until she next has the floor — the
same path a finished background job takes, so a deploy that lands mid-sentence
never interrupts you. `GET /state` is a poll for what she is doing; `GET /events`
is the live stream and is what the screen and the orb both read.

Both are guarded like the talk button: a browser claiming to be elsewhere is
refused, a client that says nothing — curl, a CI job — is not. Neither can run
anything. The route that *can*, `POST /settings/admin`, is stricter. Full table:
[SPEC.md](docs/SPEC.md#the-http-surface).

Setting a tool to run in the background detaches the work: IRA answers immediately, a soft pip
sounds when it finishes, and the words wait until she next has the floor.

### Wingman

[Wingman](https://github.com/vedantnimbarte/wingman) is a terminal coding
agent, and the one capability that is not an MCP server you can add: it is an MCP
*client*, not a server, so IRA speaks its HTTP API directly
([decisions/0012](docs/decisions/0012-wingman-is-a-built-in-not-an-mcp-shim.md)).

```powershell
wingman serve                       # defaults to port 8787
$env:IRA_WINGMAN_URL = "http://127.0.0.1:8787"
```

That is the whole setup. `IRA_WINGMAN_TOKEN` is needed only if the daemon
requires one, and `IRA_WINGMAN_PROJECT` only if you want something other than
the first project it lists. Without `IRA_WINGMAN_URL`, or if nothing answers at
it, the tool is never registered and the model is never told about it.

Asking for code by voice is a write, so it asks first, and it is a background
job, so a turn that takes ten minutes does not hold the conversation open.

## Teaching her something

A skill is one Markdown file in `skills/` beside IRA. The filename is its name,
the front matter says when to use it, and the rest is instructions:

```markdown
---
description: How I write a standup update. Use when asked for one.
---

Three lines: yesterday, today, blockers. Name people, not tickets.
Say what is blocked before what is done — that is the only part anyone acts on.
```

Drop the file in and IRA follows it when it applies — or write it in the
settings window, which creates the file for you and picks it up immediately.
Either way there is a switch per skill, and the `skill` tool only exists while
at least one is on.

The window edits files rather than owning them: a skill stays a `.md` you can
open in an editor, diff and commit. The database only records which ones exist
and which are on.

Only the descriptions are in the prompt every turn; a body is fetched by a tool
call and costs only the turn that needed it. Ten skills of a page each in the
system prompt would cost more per turn than most turns contain — the same
reason a server has a switch per tool. Bodies are read once at start-up and held
in memory, so the tool that serves them takes a name from a fixed list and never
touches a path.

A skill that needs to carry something — a template, a checklist — can be a
folder instead: `skills/standup/SKILL.md` with the files beside it. They are
listed to her and fetched one at a time, so a long template is not in every
prompt that merely mentions the skill.

Skills are **prompt-level**: text that shapes an answer. Something that *runs* is
an MCP server, above — and stays one, for the reasons in
[decisions/0016](docs/decisions/0016-skills-are-markdown-loaded-by-a-tool-call.md).
Full rules — the caps, what happens with no description, what an empty file does
— are in [SPEC.md](docs/SPEC.md#skills).

## The screen

While IRA runs there is a page at <http://127.0.0.1:8180> — live transcript,
tool calls and their results, replies in full, and every turn's timings. It is
a browser tab rather than a window, which is a deliberate trade
([decisions/0009](docs/decisions/0009-the-screen-is-a-served-page.md)).

Her orb is on the left, larger, with what she is doing, the talk button, and
where the last answer's time went. The conversation is beside it, a question at
a time. A tool is one line; open it for exactly what was sent and what came
back. One that failed says why without being opened.

`POST /talk` takes the floor, or interrupts if IRA is speaking. There is a button
on the page; binding it to a real hotkey is your OS's job, not IRA's:

```
curl -X POST http://127.0.0.1:8180/talk
```

A browser may press it only from IRA's own page: this route opens the
microphone, and a cross-origin post needs no reply to have its effect. Clients
that send no `Origin` or `Sec-Fetch-Site`, curl included, are unaffected.

IRA only tells the model it has a screen while a page is actually open.
`IRA_UI=off` disables it.

### The orb

A tab does not tell you IRA is running while you are working in something else.
So there is also a small always-on-top orb in the bottom-left corner, over
whatever you are doing — the same one as on the website, a dark core with a lit
rim inside a dial. With more than one monitor it is on the one your pointer is
on: half a second after the pointer settles on another screen, the orb fades
out and back in at that screen's corner, and the corner widget goes with it.

| | |
|---|---|
| cyan, dim and barely moving | idle — running, waiting for the wake word |
| a ring flashes out, a short arc chases round the dial | listening |
| the surface churns, the arc lengthens | thinking |
| bright and rippling, an arc fills round the dial | speaking — interrupt her |
| the arc stops where she did and turns amber | you interrupted her |
| amber, almost still | asking whether to do something |
| grey, nothing moving | IRA is not running, or has stopped |

Click it to take the floor, click again to interrupt: it is the talk control,
which is otherwise a button on a page you would have to go and find. The window
hit-tests by alpha, so a click that misses the orb goes to whatever is behind it
rather than to IRA.

Hover it and a gear appears; pressing that opens a settings window.

### Settings

Keys, URLs and model ids, in a window, saved one at a time and used by the next
thing IRA says — nothing restarts:

| | |
|---|---|
| `ANTHROPIC_API_KEY` · `GROQ_API_KEY` · `IRA_LLM_KEY` | the OS keyring |
| `IRA_STT_ENGINE` · `IRA_WHISPER_MODEL` · `IRA_STT_URL` · `IRA_LLM_URL` · `IRA_LLM_MODEL` · `IRA_TTS_ENGINE` · `IRA_KOKORO_VOICE` · `IRA_WIDGETS` | `ira.local.db`, gitignored |

Those two stores are the only places IRA looks. **The environment is not read** —
it used to be the fallback under both, and a key on a command line ends up in
shell history, in `ps`, and in whatever CI log echoed the step that set it. The
keyring is the platform's own: Credential Manager on Windows, Keychain on macOS,
Secret Service elsewhere. Clearing a field clears it, which is the way back to
the default provider, and an empty one says what IRA does instead of it.

`ira set <NAME> <VALUE>` writes the same two stores from a terminal, which is how
the first key gets in: the start-up check for a missing key fires long before
there is a window to type one into.

Keys never go in a file, and are never read back out — the window is told
whether one is stored, not what it is, so it cannot show you a key you have
forgotten and neither can anything else that can reach the port. Saving is
guarded the way `POST /talk` is. Only those six fields can be written.

It is a webview, having just established that one cannot be transparent: the orb
stays drawn because the orb needs alpha, and a form does not
([decisions/0014](docs/decisions/0014-settings-are-editable-while-she-runs.md)).
The same page is at <http://127.0.0.1:8180/settings> in a tab, which is how to
look at it if the window will not open.

The website's orb, drawn: a dark core with a cyan rim that heaves and ripples,
a shell of dust, two tilted rings, and a dial around it with no text on it.
State is carried by how the surface moves and by two arcs on the dial — one
chasing round while she works, one filling with how much of her reply she has
said. That is the audio she has played over the audio made so far: the reply
streams, so its full length is not known until she has finished it, and the
arc can step back a little when a sentence lands faster than she speaks it
([decisions/0022](docs/decisions/0022-the-orb-is-the-websites.md)).

The orb and the corner widget are drawn at the display's own resolution and
redrawn when its scale changes, and both step out of the way while a
full-screen app, a game or a presentation has the screen. Screen sharing cannot
be detected — a meeting app does not tell anyone it is sharing — so hide the
widget before sharing if what she said should stay private.

It reads the same events the page reads, straight off the broadcast. It is
**drawn** rather than rendered: a webview window cannot be made transparent on
Windows 11, and five ways of asking were measured before giving up on it, so the
orb is a rasterised bitmap pushed to a layered window. That is also why it has
no HTML and needs no WebView2 —
[decisions/0013](docs/decisions/0013-the-orb-is-an-overlay-on-the-same-stream.md).

The orb deliberately does **not** count as a screen: it shows a colour, not a
transcript, and IRA must not claim to have put anything on it. `IRA_ORB=off`
disables it. Windows only for now, and every way it can fail — no display, a
window that will not open, a bitmap that will not allocate — is a missing light
and never a broken IRA.

### The corner widget

A panel at the top left, in the website's dark-glass style with its corner
brackets, says in words what the orb says as a light: her state; what she last
heard and said, or the question she is asking you; the last turn's time split
into hearing, thinking and her voice, marked if you cut in; the last tool she
used and whether it worked; and the model, where hearing happens, her voice,
and how many MCP servers are live.

It opens when she wakes and closes eight seconds after she is idle again, so
the corner is yours the rest of the time
([decisions/0024](docs/decisions/0024-the-corner-shows-only-during-a-turn.md)).
Clicks go straight through it to the window underneath. It reads the same
events as the orb and, like it, does not count as a screen: IRA never tells you
she has put something on it. Hide it under **On screen** in the settings
window, or with `ira set IRA_WIDGETS off`. It is drawn the same way as the
orb, with Archivo set by a small text library, since a webview cannot be
transparent
([decisions/0023](docs/decisions/0023-the-corners-show-what-she-is-doing.md)).

## Swapping the brain

Anthropic direct is the default. `IRA_LLM_URL` switches to the OpenAI
chat-completions format, which OpenRouter, LM Studio, Ollama, vLLM and llama.cpp
all speak:

```powershell
ira set IRA_LLM_URL   https://openrouter.ai/api/v1/chat/completions
ira set IRA_LLM_KEY   sk-or-...
ira set IRA_LLM_MODEL anthropic/claude-sonnet-4.5   # the gateway's id, not Anthropic's
```

Whatever the model, keep it fast. Time-to-first-sentence is what you hear — a
reasoning model that deliberates four seconds before its first token feels broken
in a voice loop no matter how good the answer is. On OpenRouter IRA asks for
reasoning to be switched off, which took DeepSeek V4.1 Flash from 10 s to 6.6 s
for a two-sentence reply; a model that insists on reasoning is asked once, then
left alone.

## Running offline

Transcription is local by default. IRA runs whisper.cpp's `whisper-server`
herself — started with her, restarted if it dies, stopped when she exits — and
picks the build from `nvidia-smi`: a driver that supports CUDA 12 gets the GPU
pack and `small.en`, anything else the CPU pack and `tiny.en`. The settings
window switches between this machine and Groq, and picks the model:

```powershell
ira set IRA_STT_ENGINE cloud        # Groq; needs GROQ_API_KEY
ira set IRA_STT_ENGINE local        # back again
ira set IRA_WHISPER_MODEL base.en   # downloaded and loaded on the next start
```

**Local never falls back to Groq**, however it fails — choosing it is choosing
that audio stays here. It degrades within the machine instead: the CPU build if
the GPU one will not run, then `whisper-cli` if no server will. Groq, when
chosen, falls back to local if local is installed.
`IRA_STT_URL` points her at a whisper-server you run yourself instead.
Numbers and trade-offs: [BASELINE.md](docs/BASELINE.md).

Wake word, endpointing and speech always happen here, and so does
transcription unless you choose Groq. The model is the one stage that still
needs the network.

## Her voice

Kokoro-82M, on this machine: a neural voice that sounds like a person rather
than a reader, and costs about 300 ms more before she starts speaking than
Piper does. Eight voices, Heart by default; picking one in the settings window
says a line in it.

```powershell
ira set IRA_KOKORO_VOICE bf_emma   # heard from her next sentence
ira set IRA_TTS_ENGINE piper       # the quicker, plainer voice
```

Piper keeps running underneath either way. If Kokoro is not downloaded or will
not load, Piper says everything instead of her going quiet
([0021](docs/decisions/0021-kokoro-is-the-voice.md)).

## Knobs

Everything worth tuning is a `const` at the top of `main.rs`.

| Const | Default | Symptom if wrong |
|---|---|---|
| `ENDPOINT_MS` | 700 | Too low: cuts you off mid-thought. Too high: sluggish. |
| `SPECULATE_MS` | 200 | Transcription starts here. The saving is the gap to `ENDPOINT_MS`. |
| `BARGE_IN_MS` | 250 | Too low: a cough stops her. Too high: interrupting feels laggy. |
| `BARGE_IN_GRACE_MS` | 300 | Measured from her first sound, not from the start of the turn. |
| `FOLLOW_UP_MS` | 2000 | How long the floor stays open with no wake word. |
| `CONFIRM_TIMEOUT_MS` | 6000 | Silence in answer to a confirmation. Silence is not consent. |
| wake threshold | 0.5 | Too low: fires on the TV. Too high: you repeat yourself. |

Every environment variable is listed in
[SPEC.md](docs/SPEC.md#environment-variables), and the six provider settings —
which are not environment variables — in
[the section after it](docs/SPEC.md#provider-settings). The ones you are most
likely to want: `IRA_DATA`, `IRA_STT_URL`, `IRA_LLM_URL`, `IRA_PTT`, `IRA_UI`,
`IRA_CONFIG`, `IRA_TRANSCRIPT`, `IRA_WINGMAN_URL`.

## Docs

[docs/INDEX.md](docs/INDEX.md) is the map. In reading order:
[PRD](docs/PRD.md) (what and why) ·
[ROADMAP](docs/ROADMAP.md) (ten phases, and where they got to) ·
[ARCHITECTURE](docs/ARCHITECTURE.md) (how, and why it is shaped this way) ·
[SPEC](docs/SPEC.md) (implementable detail) ·
[BASELINE](docs/BASELINE.md) (measured latency) ·
[TEST-PLAN](docs/TEST-PLAN.md) (how we know it works).

Decisions live individually under [docs/decisions/](docs/decisions/) — including
the rejected ones, each with a section saying what would change it.

## What has not been verified

Kept here rather than buried, because it is the honest shape of the project.

- **A live microphone.** Barge-in, the wake word, ducking, press-to-talk and the
  follow-up window are all acoustic, and all of them have only ever been
  exercised by replaying WAV files through the real pipeline.
- **A real model.** Every measurement so far used a local stub, so
  time-to-first-token has never been observed above zero. The latency work in
  [BASELINE.md](docs/BASELINE.md) optimised the transcription half of a budget
  whose model half is unmeasured.
- **macOS, and any ARM machine.** CI now runs the POSIX setup script and a
  full turn on Ubuntu x86-64 every push, which is how two real bugs in it
  were found. The Darwin and aarch64 branches of that script have still
  never run. The `.dmg` a release publishes is built by CI and has never
  been opened by anyone: it compiles, and nothing beyond that is known.
- **Anything driven by a real model.** Every measurement and every completed
  turn used a stub, which is why `ttft_ms` has never been above zero. Wingman
  is connected to the real `wingman serve` 0.3.0 and a turn runs end to end,
  but behind a stub it answers and stops — so it has never edited a file or
  run its verification gate through IRA. kortex-memory is connected and
  verified against a stub of its sixteen tools, never the real server.

## Tests

`cargo test` — 86 tests, no network, microphone or API key needed.

They aim at failures that are **silent** rather than loud, because those are the
ones that survive a code review:

- Silero reporting no speech, ever. Feeding it 512 samples where it wants 576
  runs without error and never fires, so endpointing quietly stops working — a
  test that only checks "silence reads as silence" passes against a dead VAD.
  `speech_reads_as_speech` plays a real recording, and is the one that would have
  caught it.
- Reading one model's SSE frames with the other's rules: no text, no exception,
  IRA simply goes mute.
- A tool from a server that describes itself as harmless walking through the
  confirmation gate.
- A sentence from an interrupted turn being spoken after the interruption.
- A page in another tab pressing talk. `POST /talk` opens the microphone, and
  loopback does not stop a cross-origin post from any site you have open.
- Markdown reaching Piper, so a stray `**` is read out as "asterisk asterisk".
- A state the orb has no colour for. It keeps the last one it knew and says
  nothing, so the light is simply wrong from then on.
- The orb losing its transparency and becoming a square on top of your work.
  `the_corners_are_clear_in_every_state` rasterises a frame and reads the alpha
  back, which is the whole claim without needing a window.
- The orb going dark. A glow stuck at zero or an accent that eases to grey
  still paints a perfectly convincing disc.
- A setting still being read from the environment after the environment stopped
  being a place IRA reads from, or a cleared one that does not stay cleared.

Tests needing a real service skip with a note rather than fail, so a fresh clone
passes: the ONNX ones when `models/` is empty, the local-STT one unless
`IRA_STT_URL` is set.

Set `IRA_AUDIO_FILE` to replay a WAV instead of opening the microphone — that is
how the loop itself is exercised, and how the latency numbers were measured.
There is still no test for "feels right".

## Wake word

`hey_jarvis` is a pretrained openWakeWord model, used so this runs today. A real
"IRA" model is a Colab training run against the same three-stage chain — only
`hey_jarvis_v0.1.onnx` changes, no code does.

openWakeWord is Apache-2.0 and free commercially. Porcupine has a built-in
"jarvis" keyword and is far less code, but its commercial licensing does not fit.

**Wake latency floor:** openWakeWord needs ~2.2 s of audio in its window before
the classifier can fire at all — 76 mel frames to reach the first embedding, then
16 embeddings at 80 ms each. In use the window is always full, so this only shows
up in the first couple of seconds after start-up.

## Deliberate shortcuts

Each is marked with a `ponytail:` comment where it lives.

| Shortcut | Ceiling | Upgrade when |
|---|---|---|
| No echo cancellation | Headphones or press-to-talk | Someone reports the talk button is not enough |
| Fixed 8-turn history | No real memory | kortex-memory over MCP |
| VAD-only endpointing | Cuts off mid-thought pauses | A semantic turn model earns its false positives |
| Cheap linear resampler | Slight aliasing | Only if word-error-rate measurably suffers |
| Piper respawn on barge-in | ~250 ms before she can speak again | If interruption recovery feels slow — keep a warm spare |
| Background jobs in memory | Lost on restart, and reported as lost | Jobs routinely outlive the process |
| No schema versioning | A column cannot change type or meaning | The first change that is not a new table |

## Licence

[MIT](LICENSE). Do what you like with her, keep the copyright notice.

What she *downloads* is not hers to license, and each keeps its own terms:
[openWakeWord](https://github.com/dscripka/openWakeWord) (Apache-2.0),
[Silero VAD](https://github.com/snakers4/silero-vad) (MIT),
[Piper](https://github.com/rhasspy/piper) (MIT) and the
[Amy voice](https://huggingface.co/rhasspy/piper-voices) (MIT model, CC-BY
dataset). Nothing here redistributes any of them — `ira fetch` gets them from
their own releases, which is the other reason a first start downloads rather
than an installer bundling.
