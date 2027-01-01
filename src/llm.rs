//! Streaming LLM call, chunked into sentences.
//!
//! Sentences, not tokens, are the unit that matters here: TTS can start speaking
//! the first sentence while the model is still writing the second. That overlap
//! is most of the perceived latency win in a voice loop.
//!
//! Every value below is read through [`crate::settings`], which is the
//! environment plus whatever the settings window has saved over it -- and read
//! per request, so a key entered while she is running is used by the next
//! sentence.
//!
//! Anthropic direct by default. Set `IRA_LLM_URL` to talk to anything speaking
//! the OpenAI chat-completions wire format instead -- OpenRouter, LM Studio,
//! Ollama, vLLM, llama.cpp:
//!
//!   $env:IRA_LLM_URL   = "https://openrouter.ai/api/v1/chat/completions"
//!   $env:IRA_LLM_KEY   = "sk-or-..."                    # omit for a local server
//!   $env:IRA_LLM_MODEL = "anthropic/claude-sonnet-4.5"  # provider's own id
//!
//! Only three things differ between the two: where the system prompt goes, the
//! auth header, and where the text sits in each SSE frame.

use crate::metrics::Timings;
use crate::tool::{Host, Latency, ToolCtx, ToolOutcome};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use futures_util::StreamExt;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const MODEL: &str = "claude-sonnet-5";

/// Brevity is the whole personality. An assistant that reads paragraphs aloud is
/// unusable no matter how good the answer is.
const SYSTEM_HEAD: &str = "You are IRA, a voice assistant. You are being spoken to \
and your reply is read aloud, so answer in at most two short sentences. No \
markdown, no lists, no code blocks, no emoji. ";

/// Said only when a page is actually open. IRA once shipped a prompt telling it
/// to claim it had "put the detail on screen" when there was no screen at all;
/// promising one nobody is watching is the same lie with extra steps.
const SYSTEM_SCREEN: &str = "If the answer needs more room, say the short version \
aloud and tell them the rest is on the screen -- your full reply is shown there. ";

const SYSTEM_NO_SCREEN: &str = "If the answer genuinely needs more room, give the \
one-line version and offer to go into detail if they ask. ";

const SYSTEM_TAIL: &str = "When you need a tool, call it without saying anything \
first -- speech cannot be taken back, so never start a sentence you might have to \
abandon.";

/// The system prompt, which depends on whether anyone is watching the screen.
pub fn system(screen: bool) -> String {
    let middle = if screen { SYSTEM_SCREEN } else { SYSTEM_NO_SCREEN };
    format!("{SYSTEM_HEAD}{middle}{SYSTEM_TAIL}")
}

/// Spoken while a `Slow` tool runs. Fixed, because a filler that needs a model
/// round trip to produce defeats its own purpose.
const FILLER: &str = "Let me check.";

/// Rounds of tool-calling before IRA answers with whatever it has.
///
/// ponytail: two tools deep is plenty for a voice turn, and each round is a
/// whole model round trip the user waits through. Raise it when something
/// genuinely needs a chain, not before.
const MAX_ROUNDS: usize = 3;

/// A tool call accumulated across streaming frames.
#[derive(Default)]
struct Call {
    id: String,
    name: String,
    /// Raw JSON, arriving in pieces.
    args: String,
}

impl Call {
    fn ready(&self) -> bool {
        !self.name.is_empty()
    }

    fn args(&self) -> Value {
        serde_json::from_str(&self.args).unwrap_or_else(|_| json!({}))
    }
}

/// Folds one SSE frame into an accumulating tool call.
///
/// Both formats dribble the arguments in as text fragments across many frames,
/// so this appends rather than assigns. Returns true if the frame carried
/// tool-call data, which is how the caller knows a call is in progress.
fn fold_tool_call(v: &Value, openai: bool, call: &mut Call) -> bool {
    if openai {
        let Some(tc) = v["choices"][0]["delta"]["tool_calls"].get(0) else {
            return false;
        };
        if let Some(id) = tc["id"].as_str() {
            call.id.push_str(id);
        }
        if let Some(name) = tc["function"]["name"].as_str() {
            call.name.push_str(name);
        }
        if let Some(args) = tc["function"]["arguments"].as_str() {
            call.args.push_str(args);
        }
        return true;
    }

    // Anthropic opens a content block for the call, then streams the input as
    // partial JSON.
    if v["type"] == "content_block_start" && v["content_block"]["type"] == "tool_use" {
        call.id = v["content_block"]["id"].as_str().unwrap_or_default().to_string();
        call.name = v["content_block"]["name"].as_str().unwrap_or_default().to_string();
        return true;
    }
    if v["type"] == "content_block_delta" && v["delta"]["type"] == "input_json_delta" {
        if let Some(frag) = v["delta"]["partial_json"].as_str() {
            call.args.push_str(frag);
        }
        return true;
    }
    false
}

/// Folds a frame's token usage into the turn, if it carries any.
///
/// Anthropic reports usage unprompted: the input count on `message_start` and
/// the output count on `message_delta`. OpenAI-compatible endpoints report it
/// only when asked with `stream_options`, which is not sent -- an unknown field
/// would break a gateway that rejects them, and a working conversation is worth
/// more than a token count. Those setups report zero, which is why the field
/// says `in_tokens` rather than pretending to be a bill.
fn fold_usage(v: &Value, timings: &Timings) {
    let usage = if v["type"] == "message_start" {
        &v["message"]["usage"]
    } else {
        &v["usage"]
    };
    if let Some(n) = usage["input_tokens"].as_u64().or(usage["prompt_tokens"].as_u64()) {
        timings.in_tokens.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(n) = usage["output_tokens"]
        .as_u64()
        .or(usage["completion_tokens"].as_u64())
    {
        timings.out_tokens.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Tool definitions in whichever shape the endpoint expects.
fn tool_defs(host: &Host, openai: bool) -> Vec<Value> {
    host.specs()
        .into_iter()
        .map(|s| {
            if openai {
                json!({
                    "type": "function",
                    "function": {
                        "name": s.name,
                        "description": s.description,
                        "parameters": s.schema,
                    }
                })
            } else {
                json!({
                    "name": s.name,
                    "description": s.description,
                    "input_schema": s.schema,
                })
            }
        })
        .collect()
}

/// The two messages that record a completed tool call: what IRA asked for, and
/// what came back. Appended to the conversation before asking again.
fn tool_exchange(call: &Call, result: &str, openai: bool) -> (Value, Value) {
    if openai {
        (
            json!({
                "role": "assistant",
                // Optional to OpenAI, but some local servers refuse the whole
                // request without it, and the turn ends in silence.
                "content": null,
                "tool_calls": [{
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.args },
                }],
            }),
            json!({ "role": "tool", "tool_call_id": call.id, "content": result }),
        )
    } else {
        (
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.args(),
                }],
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call.id,
                    "content": result,
                }],
            }),
        )
    }
}

/// Words a reply's opening clause needs before a comma may end it. Fewer, and
/// "Well, ..." becomes its own clipped utterance; this many is already a phrase
/// that sounds finished with a comma's fall.
const FIRST_CLAUSE_WORDS: usize = 5;

/// Flush at sentence ends, or at a word boundary if one sentence runs long.
///
/// `first` is the reply's opening chunk, which may also end at a comma. Nothing
/// is heard until the first chunk is synthesised whole, and a neural voice
/// takes a second or more over a long sentence; its first clause is ready in a
/// fraction of that. Later chunks wait for the full stop, because by then
/// speech is already playing and a whole sentence is said more naturally.
fn split_sentence(buf: &mut String, first: bool) -> Option<String> {
    let bytes = buf.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        // Whitespace (or end of buffer) after the mark, so "3.50", "e.g." and
        // "1,000" are not each cut in two.
        let boundary = bytes.get(i + 1).is_none_or(|n| n.is_ascii_whitespace());
        if matches!(c, b'.' | b'!' | b'?') && boundary && i >= 1 {
            let s: String = buf.drain(..=i).collect();
            return Some(s.trim().to_string());
        }
        // End of buffer is not enough for a comma: the next delta may be "000".
        if first
            && c == b','
            && bytes.get(i + 1).is_some_and(|n| n.is_ascii_whitespace())
            && buf[..i].split_whitespace().count() >= FIRST_CLAUSE_WORDS
        {
            let s: String = buf.drain(..=i).collect();
            return Some(s.trim().to_string());
        }
    }
    if buf.len() > 160 {
        if let Some(sp) = buf.rfind(' ') {
            let s: String = buf.drain(..=sp).collect();
            return Some(s.trim().to_string());
        }
    }
    None
}

/// The text carried by one SSE frame, for whichever wire format is in use.
///
/// Both are quiet about frames that carry no text -- Anthropic's `message_start`,
/// OpenAI's opening role-only delta -- so `None` is routine, not an error.
fn delta_text(v: &serde_json::Value, openai: bool) -> Option<&str> {
    if openai {
        v["choices"][0]["delta"]["content"].as_str()
    } else if v["type"] == "content_block_delta" {
        v["delta"]["text"].as_str()
    } else {
        None
    }
}

/// Streams the reply, sending each finished sentence to `out`.
///
/// Wide because a turn genuinely depends on all of it. A context struct would
/// move the arguments rather than remove them.
#[allow(clippy::too_many_arguments)]
/// Returns the full text. Cancelling drops the HTTP stream mid-flight.
pub async fn stream(
    client: &reqwest::Client,
    history: &[(String, String)],
    user: &str,
    out: mpsc::Sender<(String, CancellationToken)>,
    cancel: CancellationToken,
    timings: &Timings,
    host: &Host,
    screen: bool,
) -> Result<String> {
    let url = crate::settings::get("IRA_LLM_URL");
    let openai = url.is_some();
    let system = system(screen);

    let mut messages = Vec::new();
    // OpenAI carries the system prompt as the first message; Anthropic takes it
    // as a top-level field.
    if openai {
        messages.push(json!({"role": "system", "content": system}));
    }
    for (u, a) in history {
        messages.push(json!({"role": "user", "content": u}));
        messages.push(json!({"role": "assistant", "content": a}));
    }
    messages.push(json!({"role": "user", "content": user}));

    let mut tools = (!host.is_empty()).then(|| tool_defs(host, openai));
    let mut said = String::new();

    let mut memory = memory_call(host, history, user);

    for round in 0..MAX_ROUNDS {
        let r = match memory.take() {
            Some(call) => Round::Tool(call, String::new()),
            None => {
                one_round(
                    client, &url, openai, &system, &messages, tools.as_ref(), &out, &cancel,
                    timings, round == 0,
                )
                .await?
            }
        };

        let (call, before) = match r {
            Round::Text(text) => {
                said.push_str(&text);
                return Ok(said);
            }
            Round::Tool(call, before) => (call, before),
        };
        said.push_str(&before);

        // A holding phrase, before the wait rather than after it.
        if host.latency(&call.name) == Some(Latency::Slow)
            && out.send((FILLER.into(), cancel.clone())).await.is_err()
        {
            return Ok(said);
        }

        tracing::info!(tool = %call.name, args = %call.args, "calling tool");
        let started = Instant::now();
        let ctx = ToolCtx { transcript: user.to_string(), cancel: cancel.clone() };
        let outcome = host.call(&call.name, call.args(), &ctx).await;
        timings.tool_ms.fetch_add(
            started.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        timings
            .tool_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // A refusal cancels the turn from the loop's side, so there is nothing
        // left to ask the model about.
        if cancel.is_cancelled() {
            return Ok(said);
        }

        let result = match outcome {
            Ok(ToolOutcome::Answer(s)) if call.id == LOOKED_UP => {
                // As part of the question, with no tools and no conversation
                // before it. As a tool's result, Qwen2.5 1.5B had the answer in
                // front of it and said "I do not know that yet" for 6 questions
                // in 10. With the conversation it repeated its last answer: 8 of
                // 16 right, and 16 of 16 without.
                messages.truncate(usize::from(openai));
                messages.push(
                    json!({ "role": "user", "content": format!("{s}\n\nQuestion: {user}") }),
                );
                tools = None;
                continue;
            }
            Ok(ToolOutcome::Answer(s)) => s,
            Ok(ToolOutcome::Silent) => "Done.".into(),
            Ok(ToolOutcome::Started(id)) => {
                format!("Started as job {id}. It will report when it finishes.")
            }
            // The model phrases the failure, which keeps it inside the
            // conversation rather than ending the turn on a canned line.
            Err(e) => {
                tracing::error!(tool = %call.name, "tool failed: {e}");
                format!("That tool failed: {e}. Tell the user briefly.")
            }
        };

        let (assistant, tool_msg) = tool_exchange(&call, &result, openai);
        messages.push(assistant);
        messages.push(tool_msg);
    }

    tracing::warn!(MAX_ROUNDS, "tool rounds exhausted");
    Ok(said)
}

/// The id of a memory search IRA started herself, so its result is told apart.
const LOOKED_UP: &str = "looked_up";

/// The memory call a turn starts with: a search for a question about the user,
/// a save for "remember that ...". None if there is no memory for it.
///
/// Not left to the model: Qwen2.5 1.5B looked it up for 4 questions in 10, made
/// up a home address for another, and once said "Understood" without saving.
/// A save still needs a spoken yes.
fn memory_call(host: &Host, history: &[(String, String)], user: &str) -> Option<Call> {
    // "Remember this." is about the sentence before it.
    let just_said = history.last().map(|(said, _)| said.as_str());
    let (id, tool, field, text) = match to_remember(user, just_said) {
        Some(fact) => ("remember", "__remember", "body", fact),
        None if asks_about_user(user) => (LOOKED_UP, "__recall", "query", user),
        None => return None,
    };
    // Only a tool that needs nothing else. Any other is for the model to fill in.
    let tool = host
        .specs()
        .into_iter()
        .find(|s| s.name.ends_with(tool) && s.schema["required"] == json!([field]))?;
    Some(Call { id: id.into(), name: tool.name, args: json!({ field: text }).to_string() })
}

/// What the user wants kept, in their own words.
///
/// "Remember to ..." is a reminder, and "remember when ..." is talk.
fn to_remember<'a>(text: &'a str, just_said: Option<&'a str>) -> Option<&'a str> {
    let bare = text.to_lowercase().replace("please", "");
    let bare = bare.trim_matches(|c: char| !c.is_alphanumeric());
    if matches!(bare, "remember this" | "remember that" | "remember it") {
        return just_said;
    }
    let mut rest = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let mut asked = false;
    while let Some((word, after)) = rest.split_once(char::is_whitespace) {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        match word.as_str() {
            "please" | "can" | "could" | "you" | "ok" | "okay" if !asked => {}
            "remember" if !asked => asked = true,
            "that" if asked => return Some(after.trim()).filter(|a| !a.is_empty()),
            "to" | "when" | "me" | "how" | "what" if asked => return None,
            _ => return asked.then(|| rest.trim()),
        }
        rest = after.trim_start();
    }
    None
}

/// Whether this is a question about the person asking it.
///
/// ponytail: English word lists. A wrong yes costs a few seconds, a wrong no
/// leaves it to the model as before. Add words when a real question is missed.
fn asks_about_user(text: &str) -> bool {
    const ASKS: &[&str] = &[
        "what", "whats", "when", "whens", "where", "wheres", "who", "whos", "which", "why", "how",
        "do", "did", "does", "am", "is", "are", "have", "has",
    ];
    const USER: &[&str] = &["i", "im", "ive", "me", "my", "mine", "we", "our"];
    // These have tools of their own, and memory would answer in their place.
    const ELSEWHERE: &[&str] =
        &["reminder", "reminders", "timer", "timers", "clipboard", "copy", "copied", "running"];

    let text = text.to_lowercase().replace(['\'', '\u{2019}'], "");
    let words: Vec<&str> =
        text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    // "No, so what's my favourite tea?"
    let first = words.iter().find(|w| !["no", "yes", "so", "and", "but", "ok", "okay", "well", "then"].contains(w));
    text.trim_end().ends_with('?')
        && first.is_some_and(|w| ASKS.contains(w))
        && words.iter().any(|w| USER.contains(w))
        && !words.iter().any(|w| ELSEWHERE.contains(w))
}

/// The outcome of one request: either the model answered, or it wants a tool.
enum Round {
    Text(String),
    /// The call, plus any text the model emitted before asking for it.
    Tool(Call, String),
}

/// Turns a raw tool result into one sentence a person would say.
///
/// A background job's result is whatever its tool returned -- JSON, a diff
/// stat, a stack trace -- and reading that aloud sounds like a machine. This is
/// one non-streaming round with no tools and no history: cheap, and nobody is
/// waiting on it, because by definition the job already finished.
///
/// **Falls back to the raw text on any failure.** A phrasing pass that fails
/// must not lose the result; hearing it awkwardly is far better than not
/// hearing it. That is also why this never returns an error.
pub async fn phrase(client: &reqwest::Client, name: &str, ok: bool, result: &str) -> String {
    let raw = format!(
        "{name} {}. {result}",
        if ok { "finished" } else { "failed" }
    );
    // Long results are truncated before they go out: this is a summary request
    // and the tail of a 40 KB log adds nothing a first sentence would use.
    let clipped: String = result.chars().take(4_000).collect();
    let ask = format!(
        "A background job called {name} has {}. Tell the user in one short \
         sentence, spoken aloud, no markdown. Say what happened, not that you \
         are reporting it. Here is what it returned:\n\n{clipped}",
        if ok { "finished" } else { "failed" }
    );

    match phrase_once(client, &ask).await {
        Ok(text) if !text.trim().is_empty() => text.trim().to_string(),
        Ok(_) => raw,
        Err(e) => {
            tracing::warn!("could not phrase the job report, reading it raw: {e:#}");
            raw
        }
    }
}

/// One non-streaming completion. Deliberately not sharing [`one_round`]: that
/// one exists to stream sentences into speech while it is still arriving, and
/// everything it does -- the sentence splitter, the tool loop, the
/// time-to-first-token mark -- is wrong for a single sentence nobody is waiting
/// on.
async fn phrase_once(client: &reqwest::Client, ask: &str) -> Result<String> {
    let url = crate::settings::get("IRA_LLM_URL");
    let openai = url.is_some();
    let messages = json!([{ "role": "user", "content": ask }]);
    let system = "You are IRA. One short spoken sentence. No markdown, no lists.";

    let mut body = json!({
        "model": crate::settings::get("IRA_LLM_MODEL").unwrap_or_else(|| MODEL.into()),
        "max_tokens": 100,
        "messages": messages,
    });
    if openai {
        body["messages"] = json!([
            { "role": "system", "content": system },
            { "role": "user", "content": ask },
        ]);
    } else {
        body["system"] = system.into();
    }

    let resp = send(client, &url, &mut body, Some(std::time::Duration::from_secs(20))).await?;
    if !resp.status().is_success() {
        return Err(anyhow!("llm {}: {}", resp.status(), resp.text().await?));
    }
    let v: Value = resp.json().await?;
    // The two shapes, read the same way they are read while streaming.
    Ok(if openai {
        v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string()
    } else {
        v["content"][0]["text"].as_str().unwrap_or_default().to_string()
    })
}

/// Set once a model has refused `reasoning` being switched off, so the rest of
/// the session stops asking.
static REASONING_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether to ask for no reasoning. OpenRouter only: it documents the field for
/// every model it serves, where another gateway may reject a field it does not
/// know -- the reason `fold_usage` sends no `stream_options` either.
fn reasoning_off(url: &Option<String>) -> bool {
    url.as_deref().is_some_and(|u| u.contains("openrouter.ai"))
        && !REASONING_REFUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sends a model request to whichever endpoint is configured.
///
/// **Reasoning is switched off on OpenRouter.** A reasoning model thinks before
/// it writes a word, and in a voice loop that is dead air: DeepSeek V4.1 Flash
/// spent about seven seconds of a fourteen-second wait thinking about "what is
/// the weather today". Two short spoken sentences do not need it. A model whose
/// reasoning is mandatory refuses the request with a 400, and then it is sent
/// again without, and never asked for again this session.
async fn send(
    client: &reqwest::Client,
    url: &Option<String>,
    body: &mut Value,
    timeout: Option<std::time::Duration>,
) -> Result<reqwest::Response> {
    let request = |body: &Value| -> Result<reqwest::RequestBuilder> {
        let req = match url {
            // A local server usually wants no key at all, so an absent one is
            // not an error here the way a missing ANTHROPIC_API_KEY is.
            Some(url) => match crate::settings::get("IRA_LLM_KEY") {
                Some(key) => client.post(url).bearer_auth(key),
                None => client.post(url),
            },
            None => client
                .post("https://api.anthropic.com/v1/messages")
                .header("anthropic-version", "2023-06-01")
                .header(
                    "x-api-key",
                    crate::settings::get("ANTHROPIC_API_KEY")
                        .ok_or_else(|| anyhow!("ANTHROPIC_API_KEY not set"))?,
                ),
        };
        let req = req.json(body);
        Ok(match timeout {
            Some(t) => req.timeout(t),
            None => req,
        })
    };

    if reasoning_off(url) {
        body["reasoning"] = json!({ "enabled": false });
    }
    let resp = request(body)?.send().await?;
    if resp.status() == reqwest::StatusCode::BAD_REQUEST && body.get("reasoning").is_some() {
        let why = resp.text().await.unwrap_or_default();
        tracing::warn!("the model would not switch reasoning off, so it stays on: {why}");
        REASONING_REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(b) = body.as_object_mut() {
            b.remove("reasoning");
        }
        return Ok(request(body)?.send().await?);
    }
    Ok(resp)
}

/// Issues one request and streams it, speaking sentences as they complete.
///
/// Wide for the same reason `stream` is: a round genuinely depends on all of
/// it, and a context struct would move the arguments rather than remove them.
#[allow(clippy::too_many_arguments)]
async fn one_round(
    client: &reqwest::Client,
    url: &Option<String>,
    openai: bool,
    system: &str,
    messages: &[Value],
    tools: Option<&Vec<Value>>,
    out: &mpsc::Sender<(String, CancellationToken)>,
    cancel: &CancellationToken,
    timings: &Timings,
    mark_ttft: bool,
) -> Result<Round> {
    let mut body = json!({
        "model": crate::settings::get("IRA_LLM_MODEL").unwrap_or_else(|| MODEL.into()),
        "max_tokens": 300,
        "stream": true,
        "messages": messages,
    });
    if !openai {
        body["system"] = system.into();
    }
    if let Some(tools) = tools {
        body["tools"] = json!(tools);
    }

    let resp = send(client, url, &mut body, None).await?;
    if !resp.status().is_success() {
        return Err(anyhow!("llm {}: {}", resp.status(), resp.text().await?));
    }

    // Time to first token separates the model's latency from ours. Without it a
    // slow turn is just slow, with nothing to point at. A tool call counts: it
    // is the first thing the model produced, even though it is not speech.
    let asked = Instant::now();
    let mut first_token = false;
    let mut mark = |timings: &Timings| {
        if mark_ttft && !first_token {
            first_token = true;
            Timings::set(&timings.ttft_ms, asked.elapsed().as_millis() as u64);
        }
    };

    let mut stream = resp.bytes_stream();
    let mut sse = String::new();
    let mut buf = String::new();
    let mut full = String::new();
    let mut call = Call::default();
    // Only a round's opening chunk may end at a comma. See `split_sentence`.
    let mut sent_any = false;

    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            c = stream.next() => match c {
                Some(c) => c?,
                None => break,
            },
        };
        sse.push_str(&String::from_utf8_lossy(&chunk));

        // SSE frames are newline-delimited; keep any partial trailing line.
        while let Some(nl) = sse.find('\n') {
            let line: String = sse.drain(..=nl).collect();
            let Some(data) = line.trim().strip_prefix("data: ") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };

            fold_usage(&v, timings);

            if fold_tool_call(&v, openai, &mut call) {
                mark(timings);
                continue;
            }

            if let Some(t) = delta_text(&v, openai) {
                mark(timings);
                full.push_str(t);
                buf.push_str(t);
                while let Some(s) = split_sentence(&mut buf, !sent_any) {
                    sent_any = true;
                    if !s.is_empty() && out.send((s, cancel.clone())).await.is_err() {
                        return Ok(Round::Text(full));
                    }
                }
            }
        }
    }

    // Whatever is left is a complete thought even without a full stop.
    let tail = buf.trim().to_string();
    if !tail.is_empty() && !cancel.is_cancelled() {
        let _ = out.send((tail, cancel.clone())).await;
    }

    if call.ready() {
        Ok(Round::Tool(call, full))
    } else {
        Ok(Round::Text(full))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn what_to_remember_is_kept_in_the_users_words() {
        for (said, kept) in [
            ("Remember that my favourite tea is chai.", Some("my favourite tea is chai.")),
            ("Please remember my sister lives in Pune.", Some("my sister lives in Pune.")),
            (">> Okay, can you remember that I prefer tea?", Some("I prefer tea?")),
            ("Remember to buy milk.", None),
            ("Remember when we met?", None),
            ("Do you remember my name?", None),
            ("Remember.", None),
            ("I can remember that.", None),
        ] {
            assert_eq!(to_remember(said, None), kept, "{said}");
        }
        for said in ["Remember this.", "Please remember that.", "Remember it, please."] {
            assert_eq!(to_remember(said, Some("I like coffee.")), Some("I like coffee."), "{said}");
            assert_eq!(to_remember(said, None), None, "{said}");
        }
    }

    #[test]
    fn only_questions_about_the_user_go_to_memory_first() {
        for yes in ["What is my favourite tea?", "When did I connect you to Kortex?", "No, so where's my car?"] {
            assert!(asks_about_user(yes), "{yes}");
        }
        for no in [
            "What is the capital of Japan?",
            "How are you today?",
            "Remember that my favourite tea is masala chai.",
            "Open my browser.",
            "Can you open my browser?",
            "What reminders do I have?",
            "What did I copy?",
        ] {
            assert!(!asks_about_user(no), "{no}");
        }
    }

    /// dlm answers 400 to an assistant message with no `content` key, so a tool
    /// ran and its result was never spoken.
    #[test]
    fn a_tool_call_message_always_has_content() {
        let call = Call { id: "1".into(), name: "recall".into(), args: "{}".into() };
        let (assistant, _) = tool_exchange(&call, "found", true);
        assert!(assistant.as_object().unwrap().contains_key("content"));
    }

    /// Real frame shapes from both wire formats. The two disagree about where
    /// the text lives and about which frames carry any, so reading one with the
    /// other's rules yields a silent empty reply rather than an error.
    #[test]
    fn reads_text_from_either_wire_format() {
        let openai = json(
            r#"{"choices":[{"delta":{"content":"Hello"},"index":0}]}"#,
        );
        let anthropic = json(
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}"#,
        );
        assert_eq!(delta_text(&openai, true), Some("Hello"));
        assert_eq!(delta_text(&anthropic, false), Some("Hello"));

        // Each format's opening frame carries no text and must not panic or
        // yield a spurious empty string.
        assert_eq!(
            delta_text(&json(r#"{"choices":[{"delta":{"role":"assistant"}}]}"#), true),
            None
        );
        assert_eq!(
            delta_text(&json(r#"{"type":"message_start","message":{"id":"x"}}"#), false),
            None
        );
        // Neither may read the other's frame, which is the failure that would
        // otherwise show up as IRA silently saying nothing.
        assert_eq!(delta_text(&anthropic, true), None);
        assert_eq!(delta_text(&openai, false), None);
    }

    #[test]
    fn splits_on_sentence_end() {
        let mut b = String::from("Hello there. How are");
        assert_eq!(split_sentence(&mut b, false).as_deref(), Some("Hello there."));
        assert_eq!(b, " How are");
        assert_eq!(split_sentence(&mut b, false), None);
    }

    /// The opening clause may end at a comma once it is a phrase; nothing else
    /// may, and neither may a number's thousands separator.
    #[test]
    fn a_reply_may_open_with_a_clause() {
        let mut b = String::from("I don't have access to weather data, so I can't");
        assert_eq!(split_sentence(&mut b, true).as_deref(), Some("I don't have access to weather data,"));
        assert_eq!(b, " so I can't");

        let mut b = String::from("I don't have access to weather data, so I can't");
        assert_eq!(split_sentence(&mut b, false), None, "only the first chunk");

        let mut b = String::from("Well, it depends on");
        assert_eq!(split_sentence(&mut b, true), None, "too short to stand alone");

        let mut b = String::from("That will cost you about 1,000 rupees");
        assert_eq!(split_sentence(&mut b, true), None, "a number is not a clause");
        let mut b = String::from("That will cost you about 1,");
        assert_eq!(split_sentence(&mut b, true), None, "the next delta may be 000");
    }

    #[test]
    fn reasoning_is_only_switched_off_on_openrouter() {
        assert!(reasoning_off(&Some("https://openrouter.ai/api/v1/chat/completions".into())));
        assert!(!reasoning_off(&Some("http://127.0.0.1:1234/v1/chat/completions".into())));
        assert!(!reasoning_off(&None));
    }

    #[test]
    fn does_not_split_decimals() {
        let mut b = String::from("It costs 3.50 dollars");
        assert_eq!(split_sentence(&mut b, false), None);
    }

    #[test]
    fn long_run_on_flushes_at_a_word_boundary() {
        // Trailing partial word: the flush must stop at the last space and
        // leave the incomplete word behind for the next delta.
        let mut b = format!("{}partial", "word ".repeat(40));
        let s = split_sentence(&mut b, false).expect("should flush");
        assert!(s.ends_with("word"), "got {s:?}");
        assert_eq!(b, "partial");
    }
}
