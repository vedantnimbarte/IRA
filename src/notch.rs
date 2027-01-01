//! The notch: what IRA is doing, in a black shape on the edge of the screen.
//!
//! [decisions/0025](../docs/decisions/0025-one-notch-instead-of-an-orb-and-a-panel.md).
//! Idle, it is a thin lip that says she is running. When she wakes it grows and
//! says what she is doing in words: listening, thinking, speaking, asking. It
//! shrinks [`LINGER`] after she is done. Resting the pointer on it opens it at
//! any time, with the last answer and what she runs on.
//!
//! It is also the talk control. A click takes the floor or interrupts, and
//! "Settings" opens the settings window. Dragged, it slides along the top, left
//! and right edges of the screen and stays where it is put. Never the bottom:
//! that is the taskbar's.
//!
//! **Drawn, not a webview.** A webview window cannot be transparent on Windows
//! 11, measured five ways in
//! [decisions/0013](../docs/decisions/0013-the-orb-is-an-overlay-on-the-same-stream.md),
//! and this sits over your work. `UpdateLayeredWindow` takes a premultiplied
//! bitmap and hit-tests by alpha, so a click beside the shape goes to whatever
//! is behind it.
//!
//! **It reads the same broadcast as the page.** Subscribing is not watching:
//! IRA does not tell the model there is a screen because this is up, so she
//! never claims to have put the detail on one.
//!
//! Windows only: `main.rs` does not declare it elsewhere. It has its own thread
//! and message loop, so nothing here can hold up the voice loop, and every
//! failure is a missing notch and never a broken IRA.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};

/// How long the notch stays open once she is idle again: long enough to read
/// the end of her reply after she finishes saying it.
const LINGER: Duration = Duration::from_secs(8);
/// How long the pointer rests on it before it opens, so crossing it on the way
/// to a browser tab does nothing.
const REST: Duration = Duration::from_millis(250);
/// How long the pointer has to stay on another monitor before the notch goes
/// after it, and how long the fade out and in take.
const FOLLOW: Duration = Duration::from_millis(500);
const MOVE_FADE: f32 = 0.15;
/// How far a press moves before it is a drag and not a click.
const SLOP: f32 = 5.0;

/// Logical size of the window, which never changes: the largest the notch gets,
/// and the two small curves that join it to the edge.
const CANVAS: (f32, f32) = (384.0, 288.0);
/// Logical sizes: the idle lip as (along the edge, out from it), the open
/// panel's width, its width with nothing but a word on it, and its header.
const LIP: (f32, f32) = (132.0, 10.0);
const WIDE: f32 = 360.0;
const NARROW: f32 = 190.0;
const HEAD: f32 = 40.0;
const PAD: f32 = 20.0;
const LINE: f32 = 20.0;
/// "Settings", at the right of the header while the pointer is on it.
const SETTINGS_ROOM: f32 = 92.0;

const TEAL: [u8; 3] = [94, 230, 216];
const AMBER: [u8; 3] = [255, 190, 92];
const RED: [u8; 3] = [255, 120, 112];
const WHITE: [u8; 3] = [245, 245, 247];
const DIM: [u8; 3] = [160, 160, 166];

/// A way of setting text: size in logical pixels, Archivo's width and weight,
/// and tracking in ems.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Style {
    size: f32,
    wdth: f32,
    wght: f32,
    track: f32,
}

const TITLE: Style = Style { size: 14.0, wdth: 104.0, wght: 600.0, track: 0.0 };
const BODY: Style = Style { size: 14.0, wdth: 100.0, wght: 400.0, track: 0.0 };
const SMALL: Style = Style { size: 12.5, wdth: 100.0, wght: 400.0, track: 0.0 };

// ------------------------------------------------------------------ what --

/// What the notch shows, folded from the broadcast.
#[derive(Clone, Debug, Default)]
struct Ai {
    /// The loop's state name, as `main::state_name` emits it.
    state: String,
    speaking: bool,
    /// False once the broadcast has closed: IRA is on her way out.
    live: bool,
    heard: String,
    reply: String,
    /// Her yes-or-no question, while she waits for the answer.
    asking: Option<String>,
    turn: Option<Times>,
    action: Option<Action>,
    /// How much of the reply has been heard, 0 to 1.
    said: f32,
    /// What went wrong with this turn, in words.
    problem: Option<&'static str>,
}

/// What she is doing, as the notch tells it apart. Not `main::State`: the
/// loop's `Holding` covers thinking and speaking as one, because barge-in has
/// to be armed across both, and out here they are the two things you most want
/// to tell apart.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Now {
    Idle,
    Listening,
    Thinking,
    Speaking,
    Asking,
    Stopped,
}

/// The last turn: milliseconds from your last word to her first, zero if she
/// never spoke, and whether you cut her off.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Times {
    total: u64,
    barged: bool,
}

/// The last tool or skill she used. `ok` is `None` while it is still running.
#[derive(Clone, Debug, PartialEq)]
struct Action {
    name: String,
    ok: Option<bool>,
}

impl Ai {
    /// Folds one event into what the notch shows.
    fn apply(&mut self, v: &serde_json::Value) {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        match v["kind"].as_str() {
            Some("state") => {
                let name = s("name");
                // Woken, rather than listening on for a follow-up: a new
                // conversation, and the last one is not what she is doing.
                if name == "listening" && matches!(self.state.as_str(), "" | "idle") {
                    self.heard.clear();
                    self.reply.clear();
                    self.turn = None;
                    self.problem = None;
                }
                self.state = name;
            }
            Some("speaking") => self.speaking = v["on"].as_bool().unwrap_or(false),
            // A new question: the old answer no longer answers anything.
            Some("heard") => {
                self.heard = s("text");
                self.reply.clear();
                self.said = 0.0;
                self.turn = None;
                self.problem = None;
            }
            Some("said") => {
                let (played, voiced) = (n("played_ms") as f32, n("voiced_ms") as f32);
                self.said = if voiced > 0.0 { (played / voiced).min(1.0) } else { 0.0 };
            }
            Some("reply") => self.reply = s("text"),
            Some("confirm") => self.asking = Some(s("question")),
            Some("answered") => self.asking = None,
            Some("tool") => {
                self.action = Some(Action { name: s("name"), ok: None });
            }
            Some("result") => {
                self.action = Some(Action { name: s("name"), ok: v["ok"].as_bool() });
            }
            Some("failed") => {
                self.problem = Some(match v["what"].as_str() {
                    Some("transcription") => "Could not make out what you said.",
                    Some("nothing heard") => "Did not hear anything.",
                    Some("the model") => "The AI model did not answer.",
                    _ => "Something went wrong.",
                });
            }
            Some("turn") => {
                self.turn = Some(Times {
                    total: n("total_ms"),
                    barged: v["barged"].as_bool().unwrap_or(false),
                });
            }
            _ => {}
        }
    }

    fn now(&self) -> Now {
        if !self.live {
            return Now::Stopped;
        }
        if self.speaking {
            return Now::Speaking;
        }
        match self.state.as_str() {
            "listening" => Now::Listening,
            "holding" => Now::Thinking,
            "confirming" => Now::Asking,
            _ => Now::Idle,
        }
    }

    /// What to call it, and in what colour: amber when she needs you.
    fn label(&self) -> (&'static str, [u8; 3]) {
        match self.now() {
            Now::Idle if self.problem.is_some() => ("Sorry", RED),
            Now::Idle => ("IRA", TEAL),
            Now::Listening => ("Listening", TEAL),
            Now::Thinking => ("Thinking", WHITE),
            Now::Speaking => ("Speaking", TEAL),
            Now::Asking => ("Asking you", AMBER),
            Now::Stopped => ("Stopped", DIM),
        }
    }

    /// Whether she is in a turn. What opens the notch by itself.
    fn busy(&self) -> bool {
        !matches!(self.now(), Now::Idle | Now::Stopped)
    }
}

/// What she is running on, for when the pointer rests on the notch.
#[derive(Clone, Debug, Default)]
struct Info {
    model: String,
    hearing: &'static str,
    voice: String,
    servers: usize,
}

impl Info {
    fn read(ui: &crate::ui::Ui) -> Self {
        let voice = if crate::settings::get("IRA_TTS_ENGINE").as_deref() == Some("piper") {
            "Piper".to_string()
        } else {
            let id = crate::settings::get("IRA_KOKORO_VOICE")
                .unwrap_or_else(|| crate::kokoro::VOICES[0].0.to_string());
            let name = crate::kokoro::VOICES
                .iter()
                .find(|(v, _)| *v == id)
                .and_then(|(_, label)| label.split(" ·").next())
                .unwrap_or(&id)
                .to_string();
            format!("Kokoro, {name}")
        };
        // Live means connected and offering tools, the settings window's
        // meaning of it -- not merely configured.
        let servers = ui
            .host()
            .map(|h| h.by_server().into_iter().map(|(s, _)| s).collect::<BTreeSet<_>>().len())
            .unwrap_or(0);
        Self {
            model: crate::settings::get("IRA_LLM_MODEL").unwrap_or_else(|| crate::llm::MODEL.into()),
            hearing: if crate::stt::local() { "Local" } else { "Groq" },
            voice,
            servers,
        }
    }
}

// ------------------------------------------------------------------ text --

/// Archivo, scaled and rendered by swash, cached per glyph.
struct Text {
    font: swash::FontRef<'static>,
    ctx: swash::scale::ScaleContext,
    /// By glyph, size in eighths of a pixel, width and weight. Bounded by the
    /// characters that ever appear in a handful of sizes, so never cleared.
    glyphs: HashMap<(u16, u32, u16, u16), Option<swash::scale::image::Image>>,
}

impl Text {
    fn new() -> Option<Self> {
        Some(Self {
            font: swash::FontRef::from_index(crate::ui::ARCHIVO_FONT, 0)?,
            ctx: swash::scale::ScaleContext::new(),
            glyphs: HashMap::new(),
        })
    }

    fn coords(&self, st: Style) -> Vec<i16> {
        self.font
            .variations()
            .normalized_coords([("wdth", st.wdth), ("wght", st.wght)])
            .collect()
    }

    /// Width of `s` in device pixels at `scale`.
    fn width(&self, s: &str, st: Style, scale: f32) -> f32 {
        let px = st.size * scale;
        let coords = self.coords(st);
        let metrics = self.font.glyph_metrics(&coords).scale(px);
        let map = self.font.charmap();
        let n = s.chars().count() as f32;
        s.chars().map(|c| metrics.advance_width(map.map(c))).sum::<f32>()
            + st.track * px * (n - 1.0).max(0.0)
    }

    /// Draws `s` from `(x, y)`, `y` being the baseline, in device pixels.
    fn draw(
        &mut self,
        pixmap: &mut tiny_skia::Pixmap,
        s: &str,
        (x, y): (f32, f32),
        st: Style,
        scale: f32,
        rgb: [u8; 3],
    ) {
        let font = self.font;
        let px = st.size * scale;
        let coords = self.coords(st);
        let metrics = font.glyph_metrics(&coords).scale(px);
        let map = font.charmap();
        let mut pen = x;
        for c in s.chars() {
            let id = map.map(c);
            let key = (id, (px * 8.0) as u32, st.wdth as u16, st.wght as u16);
            if !self.glyphs.contains_key(&key) {
                let mut scaler = self
                    .ctx
                    .builder(font)
                    .size(px)
                    .hint(false)
                    .variations([("wdth", st.wdth), ("wght", st.wght)])
                    .build();
                let image = swash::scale::Render::new(&[swash::scale::Source::Outline])
                    .format(swash::zeno::Format::Alpha)
                    .render(&mut scaler, id);
                self.glyphs.insert(key, image);
            }
            if let Some(Some(image)) = self.glyphs.get(&key) {
                blit(pixmap, image, pen.round() as i32, y.round() as i32, rgb);
            }
            pen += metrics.advance_width(id) + st.track * px;
        }
    }
}

/// Lays a glyph's coverage over the pixmap in a colour: premultiplied
/// source-over, by hand, because the coverage is a bare alpha mask.
fn blit(pixmap: &mut tiny_skia::Pixmap, image: &swash::scale::image::Image, x: i32, y: i32, rgb: [u8; 3]) {
    let (w, h) = (pixmap.width() as i32, pixmap.height() as i32);
    let p = image.placement;
    let data = pixmap.data_mut();
    for row in 0..p.height as i32 {
        let py = y - p.top + row;
        if py < 0 || py >= h {
            continue;
        }
        for col in 0..p.width as i32 {
            let px = x + p.left + col;
            if px < 0 || px >= w {
                continue;
            }
            let a = image.data[(row * p.width as i32 + col) as usize] as f32 / 255.0;
            if a <= 0.0 {
                continue;
            }
            let i = ((py * w + px) * 4) as usize;
            for (c, &v) in rgb.iter().enumerate() {
                data[i + c] = (v as f32 * a + data[i + c] as f32 * (1.0 - a)).round() as u8;
            }
            data[i + 3] = (255.0 * a + data[i + 3] as f32 * (1.0 - a)).round() as u8;
        }
    }
}

/// The longest start of `s` that fits, ending in an ellipsis if anything was
/// cut. `fits` is the measure, so this is testable without a font.
fn fit(s: &str, fits: impl Fn(&str) -> bool) -> String {
    if fits(s) {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    for n in (0..chars.len()).rev() {
        let cut = format!("{}…", chars[..n].iter().collect::<String>().trim_end());
        if fits(&cut) {
            return cut;
        }
    }
    String::new()
}

/// `s` broken into at most `lines` lines that fit, the last cut short with an
/// ellipsis if the text runs on past it.
fn wrap(s: &str, lines: usize, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut words = s.split_whitespace().peekable();
    while let Some(first) = words.next() {
        if out.len() + 1 == lines {
            let rest: Vec<&str> = std::iter::once(first).chain(words).collect();
            out.push(fit(&rest.join(" "), &fits));
            break;
        }
        let mut line = first.to_string();
        while let Some(next) = words.peek() {
            let longer = format!("{line} {next}");
            if !fits(&longer) {
                break;
            }
            line = longer;
            words.next();
        }
        // A single word longer than the line is cut rather than overflowing.
        out.push(fit(&line, &fits));
    }
    out
}

// ----------------------------------------------------------------- where --

/// The edge the notch hangs from. There is no bottom, on purpose.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Edge {
    Top,
    Left,
    Right,
}

/// Where the notch is: an edge, and how far along it from 0 to 1 -- a fraction,
/// so it means the same place on a monitor of another size.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Place {
    edge: Edge,
    along: f32,
}

/// The row it is kept in, beside the settings. Not one of them: it is set by
/// dragging and there is nothing to type.
const PLACE_ROW: &str = "notch_at";

impl Place {
    /// Top centre, where a notch is.
    const HOME: Place = Place { edge: Edge::Top, along: 0.5 };

    /// The nearest of the three edges to a point, and how far along it.
    fn nearest((x, y): (i32, i32), work: &RECT) -> Self {
        let (w, h) = ((work.right - work.left).max(1) as f32, (work.bottom - work.top).max(1) as f32);
        let (dx, dy) = ((x - work.left) as f32, (y - work.top) as f32);
        let side = dx.min(w - dx);
        if dy <= side {
            Place { edge: Edge::Top, along: (dx / w).clamp(0.0, 1.0) }
        } else {
            let edge = if dx <= w - dx { Edge::Left } else { Edge::Right };
            Place { edge, along: (dy / h).clamp(0.0, 1.0) }
        }
    }

    /// The window's top-left for a window of `size`. Kept wholly on the
    /// monitor, so the open notch is never cut off and never on two screens.
    fn origin(self, work: &RECT, (cw, ch): (i32, i32)) -> (i32, i32) {
        let centred = |from: i32, to: i32, size: i32| {
            let at = from + ((to - from) as f32 * self.along) as i32 - size / 2;
            at.min(to - size).max(from)
        };
        match self.edge {
            Edge::Top => (centred(work.left, work.right, cw), work.top),
            Edge::Left => (work.left, centred(work.top, work.bottom, ch)),
            Edge::Right => (work.right - cw, centred(work.top, work.bottom, ch)),
        }
    }

    fn to_row(self) -> String {
        let edge = match self.edge {
            Edge::Top => "top",
            Edge::Left => "left",
            Edge::Right => "right",
        };
        format!("{edge} {:.4}", self.along)
    }

    /// Anything unreadable is nowhere, and nowhere is [`Place::HOME`].
    fn from_row(row: &str) -> Option<Self> {
        let (edge, along) = row.split_once(' ')?;
        let edge = match edge {
            "top" => Edge::Top,
            "left" => Edge::Left,
            "right" => Edge::Right,
            _ => return None,
        };
        let along: f32 = along.parse().ok()?;
        (0.0..=1.0).contains(&along).then_some(Place { edge, along })
    }

    /// A panel's size on screen as (along the edge, out from it), and back: the
    /// same swap both ways.
    fn turn(self, (w, h): (f32, f32)) -> (f32, f32) {
        if self.edge == Edge::Top { (w, h) } else { (h, w) }
    }
}

// --------------------------------------------------------------- drawing --

/// The mark at the left of the header, which moves with what she is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    /// Bars, at a gentle pace while she listens and a lively one as she talks.
    Bars(f32),
    /// Three dots, taking turns.
    Dots,
    Dot,
}

/// One line of the open notch.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    Text(String, Style, [u8; 3]),
    Rule,
    /// A name and its value.
    Fact(&'static str, String),
}

/// Everything the notch says at one moment, already broken into lines.
#[derive(Clone, Debug, PartialEq)]
struct View {
    word: &'static str,
    colour: [u8; 3],
    mark: Mark,
    /// At the right of the header.
    aside: Option<(String, [u8; 3])>,
    rows: Vec<Row>,
    /// How much of her reply has been heard, while she is saying it.
    said: Option<f32>,
}

impl View {
    /// What to say. `over` is the pointer resting on it, `words` whether the
    /// conversation may be shown, and `fits` the measure.
    fn new(ai: &Ai, info: &Info, over: bool, words: bool, fits: impl Fn(&str, Style) -> bool) -> Self {
        let (word, colour) = ai.label();
        let mut rows = Vec::new();
        let mut text = |s: &str, lines: usize, st: Style, rgb: [u8; 3]| {
            // No more than could fit: wrapping measures, and a reply can be long.
            let s: String = s.chars().take(240).collect();
            rows.extend(wrap(&s, lines, |t| fits(t, st)).into_iter().map(|l| Row::Text(l, st, rgb)));
        };

        let now = ai.now();
        let mut said = None;
        match now {
            Now::Listening | Now::Stopped => {}
            Now::Thinking => {
                if words {
                    text(&ai.heard, 2, BODY, WHITE);
                }
                if let Some(a) = ai.action.as_ref().filter(|a| a.ok.is_none()) {
                    text(&format!("Using {}", a.name), 1, SMALL, DIM);
                }
            }
            Now::Speaking => {
                said = Some(ai.said);
                if words {
                    // Her words arrive once she has all of them; until then,
                    // what she is answering.
                    if ai.reply.is_empty() { text(&ai.heard, 2, BODY, DIM) } else { text(&ai.reply, 3, BODY, WHITE) }
                }
            }
            Now::Asking => {
                if words {
                    text(ai.asking.as_deref().unwrap_or_default(), 3, BODY, WHITE);
                }
                text("Say yes or no.", 1, SMALL, DIM);
            }
            Now::Idle => {
                if let Some(problem) = ai.problem {
                    text(problem, 2, BODY, RED);
                } else if words && !ai.reply.is_empty() {
                    if over {
                        text(&ai.heard, 1, SMALL, DIM);
                    }
                    text(&ai.reply, 3, BODY, WHITE);
                }
            }
        }

        if over && now != Now::Stopped {
            let hint = match now {
                Now::Thinking | Now::Speaking => "Click to interrupt. Drag to move.",
                _ => "Say \u{201c}hey Jarvis\u{201d}, or click to talk. Drag to move.",
            };
            rows.push(Row::Text(hint.into(), SMALL, DIM));
            rows.push(Row::Rule);
            rows.push(Row::Fact("Model", info.model.clone()));
            rows.push(Row::Fact("Hearing", info.hearing.into()));
            rows.push(Row::Fact("Voice", info.voice.clone()));
            let servers = match info.servers {
                0 => "None connected".to_string(),
                n => format!("{n} connected"),
            };
            rows.push(Row::Fact("Servers", servers));
        }

        let aside = if over {
            Some(("Settings".to_string(), WHITE))
        } else if now == Now::Idle {
            ai.turn.and_then(|t| {
                if t.barged {
                    Some(("Interrupted".to_string(), AMBER))
                } else {
                    (t.total > 0).then(|| (format!("{:.1} s", t.total as f32 / 1000.0), DIM))
                }
            })
        } else {
            None
        };

        let mark = match now {
            Now::Listening => Mark::Bars(3.5),
            Now::Speaking => Mark::Bars(8.0),
            Now::Thinking => Mark::Dots,
            _ => Mark::Dot,
        };
        Self { word, colour, mark, aside, rows, said }
    }

    /// The panel's logical width and height.
    fn size(&self) -> (f32, f32) {
        if self.rows.is_empty() && self.aside.is_none() {
            return (NARROW, HEAD);
        }
        let body: f32 = self.rows.iter().map(Row::height).sum();
        let bar = if self.said.is_some() { 10.0 } else { 0.0 };
        (WIDE, HEAD + body + bar + if self.rows.is_empty() { 0.0 } else { 14.0 })
    }
}

impl Row {
    fn height(&self) -> f32 {
        match self {
            Row::Text(..) | Row::Fact(..) => LINE,
            Row::Rule => 17.0,
        }
    }
}

/// The pixmap, the text, and the scale every logical coordinate is multiplied
/// by.
struct Pen<'a> {
    p: &'a mut tiny_skia::Pixmap,
    text: &'a mut Text,
    u: f32,
    /// How far the words have faded in. They are only ever on black, so a faded
    /// colour is a darker one.
    ink: f32,
}

impl Pen<'_> {
    fn fill(&mut self, path: Option<tiny_skia::Path>, rgb: [u8; 3]) {
        let Some(path) = path else { return };
        let [r, g, b] = rgb;
        let paint = tiny_skia::Paint {
            shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(r, g, b, 255)),
            anti_alias: true,
            ..Default::default()
        };
        let scale = tiny_skia::Transform::from_scale(self.u, self.u);
        self.p.fill_path(&path, &paint, tiny_skia::FillRule::Winding, scale, None);
    }

    fn inked(&self, rgb: [u8; 3], by: f32) -> [u8; 3] {
        rgb.map(|v| (v as f32 * (self.ink * by).clamp(0.0, 1.0)) as u8)
    }

    /// A bar with round ends.
    fn pill(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: [u8; 3]) {
        let r = w.min(h) / 2.0;
        if r <= 0.0 {
            return;
        }
        let mut pb = tiny_skia::PathBuilder::new();
        pb.push_circle(x + r, y + r, r);
        pb.push_circle(x + w - r, y + h - r, r);
        let core = if w > h {
            tiny_skia::Rect::from_xywh(x + r, y, w - 2.0 * r, h)
        } else {
            tiny_skia::Rect::from_xywh(x, y + r, w, h - 2.0 * r)
        };
        if let Some(core) = core {
            pb.push_rect(core);
        }
        self.fill(pb.finish(), rgb);
    }

    /// Draws `s` from `x`, its baseline at `y`.
    fn say(&mut self, s: &str, x: f32, y: f32, st: Style, rgb: [u8; 3]) {
        let (u, rgb) = (self.u, self.inked(rgb, 1.0));
        self.text.draw(self.p, s, (x * u, y * u), st, u, rgb);
    }

    fn width(&self, s: &str, st: Style) -> f32 {
        self.text.width(s, st, self.u) / self.u
    }
}

/// The notch's outline for a shape `along` by `out`, hanging from `edge` in the
/// middle of the window: two small curves where it leaves the edge, two large
/// ones at its free corners.
fn outline(edge: Edge, (along, out): (f32, f32)) -> Option<tiny_skia::Path> {
    let (cw, ch) = CANVAS;
    let middle = if edge == Edge::Top { cw / 2.0 } else { ch / 2.0 };
    // Drawn once, as if from the top, and turned for the sides.
    let at = |a: f32, d: f32| match edge {
        Edge::Top => (a, d),
        Edge::Left => (d, a),
        Edge::Right => (cw - d, a),
    };
    let (from, to) = (middle - along / 2.0, middle + along / 2.0);
    let ear = (out * 0.4).min(10.0);
    let round = (out - ear).min(20.0).min(along / 2.0);
    // How far a cubic's handles reach to stand in for a quarter circle.
    const K: f32 = 0.448;

    let mut pb = tiny_skia::PathBuilder::new();
    let (x, y) = at(from - ear, 0.0);
    pb.move_to(x, y);
    let mut curve = |a: (f32, f32), b: (f32, f32), c: (f32, f32), line: Option<(f32, f32)>| {
        if let Some((a, d)) = line {
            let (x, y) = at(a, d);
            pb.line_to(x, y);
        }
        let ((ax, ay), (bx, by), (cx, cy)) = (at(a.0, a.1), at(b.0, b.1), at(c.0, c.1));
        pb.cubic_to(ax, ay, bx, by, cx, cy);
    };
    curve((from - ear * K, 0.0), (from, ear * K), (from, ear), None);
    curve(
        (from, out - round * K),
        (from + round * K, out),
        (from + round, out),
        Some((from, out - round)),
    );
    curve(
        (to - round * K, out),
        (to, out - round * K),
        (to, out - round),
        Some((to - round, out)),
    );
    curve((to, ear * K), (to + ear * K, 0.0), (to + ear, 0.0), Some((to, ear)));
    pb.close();
    pb.finish()
}

/// Top-left of a panel `along` by `out`, in the window's logical pixels.
fn corner(edge: Edge, (along, out): (f32, f32)) -> (f32, f32) {
    let (cw, ch) = CANVAS;
    match edge {
        Edge::Top => ((cw - along) / 2.0, 0.0),
        Edge::Left => (0.0, (ch - along) / 2.0),
        Edge::Right => (cw - out, (ch - along) / 2.0),
    }
}

/// One frame: the shape at the size it has reached, and the words if they have
/// room. `t` is the mark's clock.
fn draw(pen: &mut Pen, place: Place, shape: (f32, f32), view: &View, live: bool, t: f32) {
    pen.p.fill(tiny_skia::Color::TRANSPARENT);
    pen.fill(outline(place.edge, shape), [0, 0, 0]);

    // The lip's one mark: she is running. Gone when she is not.
    if live && shape.1 < HEAD * 0.5 {
        let (len, thick) = (26.0, 2.5);
        let (x, y) = corner(place.edge, shape);
        let (w, h) = place.turn(shape);
        let (w1, h1) = place.turn((len, thick));
        pen.pill(x + (w - w1) / 2.0, y + (h - h1) / 2.0, w1, h1, [110, 150, 148]);
    }
    if pen.ink <= 0.01 {
        return;
    }

    let (w, _) = view.size();
    let (x0, y0) = corner(place.edge, place.turn(view.size()));
    let (left, right) = (x0 + PAD, x0 + w - PAD);

    let (mx, my) = (left, y0 + HEAD / 2.0);
    match view.mark {
        Mark::Bars(pace) => {
            for i in 0..5 {
                let wave = (t * pace + i as f32 * 1.3).sin() * (t * pace * 0.37 + i as f32).cos();
                let h = 4.0 + 12.0 * wave.abs();
                let rgb = pen.inked(view.colour, 1.0);
                pen.pill(mx + i as f32 * 4.5, my - h / 2.0, 2.5, h, rgb);
            }
        }
        Mark::Dots => {
            for i in 0..3 {
                let by = 0.35 + 0.65 * (0.5 + 0.5 * (t * 5.0 - i as f32 * 1.1).sin());
                let rgb = pen.inked(view.colour, by);
                pen.pill(mx + i as f32 * 7.5, my - 2.5, 5.0, 5.0, rgb);
            }
        }
        Mark::Dot => {
            let rgb = pen.inked(view.colour, 1.0);
            pen.pill(mx + 6.0, my - 4.0, 8.0, 8.0, rgb);
        }
    }
    pen.say(view.word, left + 32.0, y0 + 25.0, TITLE, WHITE);
    if let Some((s, rgb)) = &view.aside {
        let at = right - pen.width(s, SMALL);
        pen.say(s, at, y0 + 25.0, SMALL, *rgb);
    }

    let mut y = y0 + HEAD;
    for row in &view.rows {
        match row {
            Row::Text(s, st, rgb) => pen.say(s, left, y + 14.0, *st, *rgb),
            Row::Rule => {
                let rgb = pen.inked([44, 44, 46], 1.0);
                pen.pill(left, y + 7.0, right - left, 1.0, rgb);
            }
            Row::Fact(name, value) => {
                pen.say(name, left, y + 14.0, SMALL, DIM);
                let from = left + 72.0;
                let value = fit(value, |s| pen.width(s, SMALL) <= right - from);
                pen.say(&value, from, y + 14.0, SMALL, WHITE);
            }
        }
        y += row.height();
    }
    if let Some(said) = view.said {
        let (w, track, fill) = (right - left, pen.inked([44, 44, 46], 1.0), pen.inked(view.colour, 1.0));
        pen.pill(left, y + 5.0, w, 3.0, track);
        pen.pill(left, y + 5.0, (w * said.clamp(0.0, 1.0)).max(3.0), 3.0, fill);
    }
}

/// Whether a logical point is on "Settings": the right end of the header, a
/// little larger than the word.
fn settings_at(place: Place, shape: (f32, f32), (x, y): (f32, f32)) -> bool {
    let (left, top) = corner(place.edge, shape);
    let (w, _) = place.turn(shape);
    (left + w - SETTINGS_ROOM..=left + w).contains(&x) && (top..=top + HEAD).contains(&y)
}

// ---------------------------------------------------------------- window --

/// Opens the notch, on its own thread. `IRA_NOTCH=off` disables it.
pub fn spawn(ui: &crate::ui::Ui) {
    if std::env::var("IRA_NOTCH").unwrap_or_default() == "off" {
        tracing::info!("notch disabled");
        return;
    }
    let ai = Arc::new(Mutex::new(Ai { live: true, ..Ai::default() }));

    let mut events = ui.subscribe();
    let feed = ai.clone();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match events.recv().await {
                Ok(json) => match serde_json::from_str::<serde_json::Value>(&json) {
                    Ok(v) => {
                        if let Ok(mut ai) = feed.lock() {
                            ai.apply(&v);
                        }
                    }
                    Err(e) => tracing::debug!("the notch could not read an event: {e}"),
                },
                // Fell behind and missed some. She is still running, and the
                // next event puts the notch right.
                Err(RecvError::Lagged(_)) => continue,
                // The sender is gone, which means IRA is on her way out.
                Err(RecvError::Closed) => break,
            }
        }
        if let Ok(mut ai) = feed.lock() {
            ai.live = false;
        }
    });

    let ui = ui.clone();
    std::thread::spawn(move || {
        if let Err(e) = run(ai, ui) {
            tracing::error!("notch unavailable: {e}");
        }
    });
}

/// The mouse button, held down on the notch.
struct Press {
    /// Where it went down, on the screen.
    from: POINT,
    dragging: bool,
}

struct Notch {
    hwnd: HWND,
    canvas: Canvas,
    ai: Arc<Mutex<Ai>>,
    ui: crate::ui::Ui,
    text: Text,
    info: Info,
    scale: f32,
    place: Place,
    /// The monitor it is on, as an `HMONITOR`.
    on: isize,
    /// The size it has reached, as (along the edge, out from it).
    shape: (f32, f32),
    /// How far the words have faded in.
    ink: f32,
    /// The mark's clock.
    t: f32,
    last: Instant,
    /// When the slow things were last looked at: what she runs on, and whether
    /// something has the whole screen.
    checked: Instant,
    /// Since when the pointer has been on it.
    over: Option<Instant>,
    press: Option<Press>,
    /// The last moment she was in a turn, so the notch lingers after it.
    busy_at: Option<Instant>,
    hidden: bool,
    /// The monitor the pointer is on, and since when.
    pointer: (isize, Instant),
    /// 1 on screen, 0 faded out while moving to the pointer's monitor.
    shown: f32,
    /// Nothing has changed since the last frame was drawn, which is most of the
    /// day: an idle notch costs a glance ten times a second and no drawing.
    still: bool,
    /// Windows' "show animations" setting.
    motion: bool,
}

// There is one notch per process and it lives on the thread that owns the
// window, so a thread local is the whole of it.
thread_local! {
    static NOTCH: std::cell::RefCell<Option<Notch>> = const { std::cell::RefCell::new(None) };
}

fn with<T>(f: impl FnOnce(&mut Notch) -> T) -> Option<T> {
    // `try`: a window procedure can be re-entered from inside a call that moves
    // the window, and a missed frame is better than a panic.
    NOTCH.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The window class, UTF-16 for `RegisterClassW`.
const CLASS: &[u16] = &[
    b'I' as u16, b'R' as u16, b'A' as u16, b'N' as u16, b'o' as u16, b't' as u16, b'c' as u16, b'h' as u16, 0,
];
const TIMER: usize = 1;

/// Whether something has the whole screen: a full-screen app or game, or
/// Windows' presentation mode. The notch gets out of its way, and comes back
/// when it is gone.
///
/// This is what Windows itself uses to hold back notifications. There is no
/// equivalent for screen sharing: a meeting app sharing the screen does not
/// tell anyone else it is doing it.
fn screen_taken() -> bool {
    use windows_sys::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };
    let mut state = 0;
    // SAFETY: an out-parameter that outlives the call.
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    hr >= 0 && matches!(state, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
}

/// Whether Windows is set to animate. If not, the notch changes size at once.
fn animations() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION};
    let mut on: i32 = 1;
    // SAFETY: a BOOL that outlives the call, which is what this action writes.
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0) };
    on != 0
}

/// The monitor a point is on, as an `HMONITOR`.
fn monitor_at(at: POINT) -> isize {
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    // SAFETY: a plain value in, a handle out.
    unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) as isize }
}

fn pointer() -> Option<POINT> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: a POINT that outlives the call.
    (unsafe { GetCursorPos(&mut at) } != 0).then_some(at)
}

/// A monitor without its taskbar.
fn work_area(monitor: isize) -> Option<RECT> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    // SAFETY: `cbSize` is set as the API requires, and the struct is read only
    // after a non-zero return.
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        (GetMonitorInfoW(monitor as _, &mut info) != 0).then_some(info.rcWork)
    }
}

fn canvas(hwnd: HWND, scale: f32) -> anyhow::Result<Canvas> {
    Canvas::new(hwnd, (CANVAS.0 * scale).round() as u32, (CANVAS.1 * scale).round() as u32)
}

/// Puts the window where the notch's place says. Done outside any borrow:
/// moving onto a monitor with another scale is answered with `WM_DPICHANGED`
/// from inside the call, and that handler rebuilds the canvas.
fn settle() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER};
    let target = with(|n| {
        let size = (n.canvas.width as i32, n.canvas.height as i32);
        Some((n.hwnd, n.place.origin(&work_area(n.on)?, size)))
    });
    if let Some(Some((hwnd, (x, y)))) = target {
        // SAFETY: the window this thread created.
        unsafe {
            SetWindowPos(hwnd, std::ptr::null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)
        };
    }
}

fn run(ai: Arc<Mutex<Ai>>, ui: crate::ui::Ui) -> anyhow::Result<()> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{
        GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, LoadCursorW, RegisterClassW, ShowWindow, TranslateMessage,
        IDC_ARROW, MSG, SW_SHOWNOACTIVATE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };

    let text = Text::new().ok_or_else(|| anyhow::anyhow!("its font would not load"))?;

    // SAFETY: a documented constant, then a class registered with a static name
    // and a window procedure of the required signature, and a window created
    // from it. Every handle is checked before it is used.
    unsafe {
        // Drawn at the display's real resolution and told when its scale
        // changes. Per thread: the settings window opens on this one too, and
        // nothing else in IRA has a window.
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let instance = GetModuleHandleW(std::ptr::null());
        let class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance as _,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            // No brush: every pixel comes from the bitmap.
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: CLASS.as_ptr(),
        };
        RegisterClassW(&class);

        // Layered from birth, and a popup: `UpdateLayeredWindow` refuses a
        // window that has ever had a frame. A tool window so it is not in
        // alt-tab, and NOACTIVATE so a click never takes focus from what you
        // were typing in.
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            CLASS.as_ptr(),
            CLASS.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance as _,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            return Err(anyhow::anyhow!("its window would not open"));
        }

        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let canvas = canvas(hwnd, scale)?;
        let place = crate::db::settings_all()
            .ok()
            .and_then(|all| Place::from_row(all.get(PLACE_ROW)?))
            .unwrap_or(Place::HOME);
        let on = monitor_at(pointer().unwrap_or(POINT { x: 0, y: 0 }));
        let now = Instant::now();
        NOTCH.with(|cell| {
            *cell.borrow_mut() = Some(Notch {
                hwnd,
                canvas,
                ai,
                info: Info::read(&ui),
                ui,
                text,
                scale,
                place,
                on,
                shape: LIP,
                ink: 0.0,
                t: 0.0,
                last: now,
                checked: now,
                over: None,
                press: None,
                busy_at: None,
                hidden: false,
                pointer: (on, now),
                shown: 1.0,
                still: false,
                motion: animations(),
            });
        });
        settle();
        // Painted before it is shown, so nothing flashes. Each frame sets the
        // timer for the next.
        frame();
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        tracing::info!("notch up");

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// Draws one frame if there is anything to draw, and asks for the next one.
fn frame() {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetTimer;
    let Some((hwnd, wait, moved)) = with(|n| {
        let (wait, moved) = n.step();
        (n.hwnd, wait, moved)
    }) else {
        return;
    };
    // SAFETY: the window this thread created; the same id replaces the timer.
    unsafe { SetTimer(hwnd, TIMER, wait, None) };
    if moved {
        settle();
    }
}

impl Notch {
    /// One frame. Returns how long until the next, in milliseconds, and whether
    /// the notch has gone to another monitor.
    fn step(&mut self) -> (u32, bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE};
        const GLANCE: u32 = 100;

        let now = Instant::now();
        // Capped, so a frame after the machine wakes from sleep eases rather
        // than jumps.
        let dt = now.duration_since(self.last).as_secs_f32().min(0.1);
        self.last = now;
        if now.duration_since(self.checked) >= Duration::from_secs(1) {
            self.checked = now;
            let taken = screen_taken();
            if taken != self.hidden {
                self.hidden = taken;
                // SAFETY: the window this thread created.
                unsafe { ShowWindow(self.hwnd, if taken { SW_HIDE } else { SW_SHOWNOACTIVATE }) };
            }
            if self.over.is_some() {
                self.info = Info::read(&self.ui);
            }
        }
        if self.hidden {
            return (GLANCE, false);
        }

        let ai = self.ai.lock().map(|a| a.clone()).unwrap_or_default();
        if ai.busy() {
            self.busy_at = Some(now);
        }
        let dragging = self.press.as_ref().is_some_and(|p| p.dragging);
        let over = !dragging && self.over.is_some_and(|since| since.elapsed() >= REST);
        let recent = ai.live && self.busy_at.is_some_and(|at| at.elapsed() < LINGER);
        let words = crate::settings::get("IRA_WIDGETS").as_deref() != Some("off");

        let (text, u) = (&self.text, self.scale);
        let room = WIDE - 2.0 * PAD;
        let view = View::new(&ai, &self.info, over, words, |s, st| text.width(s, st, u) <= room * u);

        // While it is dragged it is the lip, so it moves as one small thing.
        let open = !dragging && (over || recent);
        let target = if open { self.place.turn(view.size()) } else { LIP };
        let k = if self.motion { 1.0 - (-dt * 16.0).exp() } else { 1.0 };
        let toward = |v: f32, to: f32| if (to - v).abs() < 0.4 { to } else { v + (to - v) * k };
        self.shape = (toward(self.shape.0, target.0), toward(self.shape.1, target.1));
        // The words wait until the shape has nearly reached them, so none is
        // ever drawn outside it.
        let near = (self.shape.0 - target.0).abs() < 6.0 && (self.shape.1 - target.1).abs() < 6.0;
        self.ink = match (open && near, self.motion) {
            (true, true) => (self.ink + dt * 8.0).min(1.0),
            (true, false) => 1.0,
            (false, _) => 0.0,
        };

        // Off to the pointer's monitor once it has settled there, and back in
        // if it comes home before the fade is done.
        let pointer = pointer().map_or(self.on, monitor_at);
        if pointer != self.pointer.0 {
            self.pointer = (pointer, now);
        }
        let leaving = self.press.is_none() && pointer != self.on && self.pointer.1.elapsed() >= FOLLOW;
        let fade = dt / MOVE_FADE;
        self.shown = if leaving { (self.shown - fade).max(0.0) } else { (self.shown + fade).min(1.0) };
        let moved = leaving && self.shown == 0.0;
        if moved {
            self.on = pointer;
        }

        let resizing = self.shape != target || (open && self.ink < 1.0);
        let lively = open || resizing || leaving || self.shown < 1.0;
        if lively || !self.still {
            if self.motion {
                self.t += dt;
            }
            self.canvas.alpha = (self.shown * 255.0).round() as u8;
            let mut pen = Pen { p: &mut self.canvas.pixmap, text: &mut self.text, u: self.scale, ink: self.ink };
            draw(&mut pen, self.place, self.shape, &view, ai.live, self.t);
            self.canvas.present();
        }
        // Once she has stopped, one more frame takes the light off the lip.
        self.still = !lively && ai.live;

        (if resizing || leaving { 16 } else if open { 33 } else { GLANCE }, moved)
    }

    /// Whether a point, in the window's own pixels, is on "Settings".
    fn on_settings(&self, x: i32, y: i32) -> bool {
        // Only once it is open: that is when the word is there to press.
        self.ink > 0.5
            && self.over.is_some_and(|since| since.elapsed() >= REST)
            && settings_at(self.place, self.shape, (x as f32 / self.scale, y as f32 / self.scale))
    }

    /// The button is down and the pointer is here, on the screen. Returns
    /// whether the notch has somewhere new to be.
    fn drag_to(&mut self, at: POINT) -> bool {
        let slop = SLOP * self.scale;
        let Some(press) = self.press.as_mut() else {
            return false;
        };
        let (dx, dy) = ((at.x - press.from.x) as f32, (at.y - press.from.y) as f32);
        if !press.dragging && dx.hypot(dy) < slop {
            return false;
        }
        press.dragging = true;
        let on = monitor_at(at);
        let Some(work) = work_area(on) else {
            return false;
        };
        let place = Place::nearest((at.x, at.y), &work);
        if (on, place) == (self.on, self.place) {
            return false;
        }
        if place.edge != self.place.edge {
            // Round a corner it is already the lip, not a panel turning.
            self.shape = LIP;
        }
        self.on = on;
        self.place = place;
        self.still = false;
        true
    }
}

/// What a click on the notch turned out to mean.
enum Click {
    Talk(crate::ui::Ui),
    Settings(Option<u16>, f32),
    Moved(Place),
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    // WM_MOUSELEAVE is filed under Controls rather than WindowsAndMessaging.
    use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, PostQuitMessage, WM_CAPTURECHANGED, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_SETTINGCHANGE, WM_TIMER,
    };
    // Where in the window, from a mouse message's packed coordinates -- signed,
    // because a captured pointer goes past the window's edges.
    let here = || ((lparam & 0xffff) as i16 as i32, ((lparam >> 16) & 0xffff) as i16 as i32);
    let on_screen = || {
        let (x, y) = here();
        let mut at = POINT { x, y };
        // SAFETY: a valid window and a POINT that outlives the call.
        unsafe { ClientToScreen(hwnd, &mut at) };
        at
    };
    match msg {
        WM_TIMER => {
            frame();
            0
        }
        // The display's scale changed, or it moved to a monitor with another
        // one: a new canvas at the new size, then its place again.
        WM_DPICHANGED => {
            let scale = (wparam & 0xffff) as f32 / 96.0;
            with(|n| match canvas(n.hwnd, scale) {
                Ok(c) => {
                    n.canvas = c;
                    n.scale = scale;
                    n.still = false;
                }
                Err(e) => tracing::error!("the notch could not follow the new scale: {e}"),
            });
            settle();
            frame();
            0
        }
        // A resolution change, or the taskbar moving: the edge moved too. A
        // monitor that was unplugged is replaced by the nearest.
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            let on = monitor_at(on_window(hwnd));
            with(|n| {
                if work_area(n.on).is_none() {
                    n.on = on;
                }
                n.motion = animations();
            });
            settle();
            // SAFETY: forwarding the message exactly as it arrived.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            let at = on_screen();
            let (arrived, moved) = with(|n| {
                let arrived = n.over.is_none();
                if arrived {
                    n.over = Some(Instant::now());
                    n.info = Info::read(&n.ui);
                }
                (arrived, n.drag_to(at))
            })
            .unwrap_or_default();
            // Windows says nothing when the pointer leaves unless it is asked
            // to, once for each time it arrives.
            if arrived {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: a TRACKMOUSEEVENT with its own size set.
                unsafe { TrackMouseEvent(&mut track) };
            }
            if moved {
                settle();
                frame();
            }
            0
        }
        WM_MOUSELEAVE => {
            with(|n| n.over = None);
            0
        }
        WM_LBUTTONDOWN => {
            let from = on_screen();
            with(|n| n.press = Some(Press { from, dragging: false }));
            // SAFETY: this thread's own window. Held so a drag goes on getting
            // moves once the pointer is off the shape.
            unsafe { SetCapture(hwnd) };
            0
        }
        // A press that went nowhere is the talk control, or Settings. One that
        // moved has put the notch somewhere, and that is kept.
        WM_LBUTTONUP => {
            let (x, y) = here();
            // Decided while borrowed, done after: opening a window dispatches
            // messages to this same procedure before it returns.
            let click = with(|n| {
                let press = n.press.take()?;
                n.still = false;
                Some(if press.dragging {
                    Click::Moved(n.place)
                } else if n.on_settings(x, y) {
                    Click::Settings(n.ui.served(), n.scale)
                } else {
                    Click::Talk(n.ui.clone())
                })
            })
            .flatten();
            // SAFETY: releases what the press above took.
            unsafe { ReleaseCapture() };
            match click {
                Some(Click::Talk(ui)) => ui.press_talk(),
                Some(Click::Settings(Some(port), scale)) => crate::window::open(port, scale),
                Some(Click::Settings(None, _)) => tracing::error!("settings needs the screen it is served from"),
                Some(Click::Moved(place)) => {
                    if let Err(e) = crate::db::settings_set(PLACE_ROW, &place.to_row()) {
                        tracing::error!("the notch's place was not saved: {e:#}");
                    }
                }
                None => {}
            }
            0
        }
        // Something else took the mouse, so no release is coming.
        WM_CAPTURECHANGED => {
            with(|n| {
                n.press = None;
                n.still = false;
            });
            0
        }
        WM_DESTROY => {
            // SAFETY: called on the window's own thread, as required.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: forwarding the message exactly as it arrived.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// A point on the window, for asking which monitor it is nearest.
fn on_window(hwnd: HWND) -> POINT {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: a valid window and a POINT that outlives the call.
    unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut at) };
    at
}

/// A device-independent bitmap, and the window it is pushed to.
///
/// Made once and reused: allocating one for every frame would be the most
/// expensive thing the notch does.
struct Canvas {
    hwnd: windows_sys::Win32::Foundation::HWND,
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    /// The DIB's own pixels, which `CreateDIBSection` hands back to write into.
    bits: *mut u8,
    pixmap: tiny_skia::Pixmap,
    width: u32,
    height: u32,
    /// So a failing paint is reported once rather than thirty times a second.
    complained: bool,
    /// How opaque the whole window is, 0 to 255, on top of each pixel's own
    /// alpha: what fades the notch out of one monitor and into another.
    alpha: u8,
}

impl Canvas {
    fn new(
        hwnd: windows_sys::Win32::Foundation::HWND,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
            BI_RGB, DIB_RGB_COLORS,
        };

        let pixmap = tiny_skia::Pixmap::new(width, height)
            .ok_or_else(|| anyhow::anyhow!("the notch bitmap {width}x{height} would not allocate"))?;

        // SAFETY: a zeroed BITMAPINFO filled in as the API requires. `bits` is
        // checked before use, and the DIB owns that memory for as long as the
        // bitmap does -- which is as long as this struct.
        let (dc, bitmap, bits) = unsafe {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: top-down, so row 0 is the top and the rows copy
                // straight across from the rasteriser.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };

            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return Err(anyhow::anyhow!("the notch could not create a device context"));
            }
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                return Err(anyhow::anyhow!("the notch could not create its bitmap"));
            }
            SelectObject(dc, bitmap as _);
            (dc, bitmap, bits as *mut u8)
        };

        Ok(Self {
            hwnd,
            dc,
            bitmap,
            bits,
            pixmap,
            width,
            height,
            complained: false,
            alpha: 255,
        })
    }

    /// Pushes whatever is in `pixmap` to the window.
    fn present(&mut self) {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
        use windows_sys::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

        // tiny-skia is premultiplied RGBA; a DIB is premultiplied BGRA. The same
        // bytes, two of them the other way round.
        let src = self.pixmap.data();
        // SAFETY: `bits` points at width*height*4 bytes owned by the DIB, which
        // is exactly the size of the pixmap of the same dimensions.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, src.len()) };
        let (dst, _) = dst.as_chunks_mut::<4>();
        let (src, _) = src.as_chunks::<4>();
        for (d, s) in dst.iter_mut().zip(src) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }

        let size = windows_sys::Win32::Foundation::SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let origin = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: self.alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: every pointer is to a local that outlives the call, and the DC
        // holds the bitmap just filled. A null destination DC and position mean
        // "the screen, where the window already is".
        let ok = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
                self.dc,
                &origin,
                0,
                &blend,
                ULW_ALPHA,
            )
        };
        // Thirty times a second, so it is said once. A failure here is a notch
        // that is not there at all, which is not a thing to leave silent.
        if ok == 0 && !self.complained {
            self.complained = true;
            // SAFETY: reads this thread's last error, right after the call.
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            tracing::error!("the notch could not paint: UpdateLayeredWindow failed, error {err}");
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::{DeleteDC, DeleteObject};
        // SAFETY: both handles were created here and are not used again.
        unsafe {
            DeleteObject(self.bitmap as _);
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    fn ai(events: &[&str]) -> Ai {
        let mut ai = Ai { live: true, ..Ai::default() };
        for e in events {
            ai.apply(&serde_json::from_str(e).unwrap());
        }
        ai
    }

    fn view(ai: &Ai, over: bool, words: bool) -> View {
        // Forty characters to a line stands in for the font.
        View::new(ai, &Info::default(), over, words, |s, _| s.chars().count() <= 40)
    }

    fn shows(v: &View, what: &str) -> bool {
        v.rows.iter().any(|r| matches!(r, Row::Text(s, ..) if s.contains(what)))
    }

    /// Fitting by a fake measure -- one unit a character -- so the cutting is
    /// checked without a font.
    #[test]
    fn long_text_is_cut_and_wrapped_to_its_room() {
        let ten = |s: &str| s.chars().count() <= 10;
        assert_eq!(fit("short", ten), "short");
        // Ten characters including the ellipsis, and no more.
        assert_eq!(fit("a much longer line", ten), "a much lo…");

        let lines = wrap("you have three things tomorrow at ten", 2, ten);
        assert_eq!(lines, vec!["you have", "three thi…"]);
        assert_eq!(wrap("one two", 2, ten), vec!["one two"]);
        assert!(wrap("", 2, ten).is_empty());
        // A word longer than the line is cut rather than spilling over.
        assert_eq!(wrap("supercalifragilistic", 2, ten), vec!["supercali…"]);
    }

    /// Top, left and right, and never the bottom, wherever it is dropped.
    #[test]
    fn it_hangs_from_the_nearest_edge_but_never_the_bottom() {
        let at = |x, y| Place::nearest((x, y), &DESK);
        assert_eq!(at(960, 20), Place::HOME);
        assert_eq!(at(5, 520), Place { edge: Edge::Left, along: 0.5 });
        assert_eq!(at(1900, 520), Place { edge: Edge::Right, along: 0.5 });
        for x in (0..1920).step_by(60) {
            assert_ne!(at(x, 1039).edge, Edge::Top, "the bottom at {x} went to the top");
        }
        // Dragged past the screen, it stops at the end of the edge.
        assert_eq!(at(-50, 2000), Place { edge: Edge::Left, along: 1.0 });
    }

    /// Against its edge, and wholly on its own monitor -- including one that
    /// starts at negative coordinates, left of the main one.
    #[test]
    fn it_stays_on_its_monitor() {
        let size = (384, 288);
        let second = RECT { left: -1280, top: 100, right: 0, bottom: 1124 };
        for work in [DESK, second] {
            for edge in [Edge::Top, Edge::Left, Edge::Right] {
                for along in [0.0, 0.3, 1.0] {
                    let (x, y) = Place { edge, along }.origin(&work, size);
                    assert!(x >= work.left && x + size.0 <= work.right, "{edge:?} {along}: x {x}");
                    assert!(y >= work.top && y + size.1 <= work.bottom, "{edge:?} {along}: y {y}");
                    match edge {
                        Edge::Top => assert_eq!(y, work.top),
                        Edge::Left => assert_eq!(x, work.left),
                        Edge::Right => assert_eq!(x + size.0, work.right),
                    }
                }
            }
        }
    }

    #[test]
    fn its_place_survives_a_restart() {
        for place in [Place::HOME, Place { edge: Edge::Left, along: 0.25 }, Place { edge: Edge::Right, along: 1.0 }] {
            assert_eq!(Place::from_row(&place.to_row()), Some(place));
        }
        for bad in ["", "top", "bottom 0.5", "top 7", "left NaN"] {
            assert_eq!(Place::from_row(bad), None, "{bad:?}");
        }
    }

    /// The states, the way the loop sends them.
    #[test]
    fn it_says_what_she_is_doing() {
        let mut a = ai(&[]);
        assert_eq!(a.now(), Now::Idle);
        assert!(!a.busy(), "nothing has happened yet");
        // Every name `main::state_name` emits. One this did not know would
        // leave it shut through a turn.
        for (name, now) in [("listening", Now::Listening), ("holding", Now::Thinking), ("confirming", Now::Asking)] {
            a.state = name.into();
            assert_eq!(a.now(), now);
            assert!(a.busy(), "{name} is a turn");
        }
        a.speaking = true;
        assert_eq!(a.now(), Now::Speaking, "speaking outranks the state");
        a.live = false;
        assert_eq!(a.now(), Now::Stopped);
        assert!(!a.busy(), "a stopped IRA must not look busy");
    }

    #[test]
    fn it_shows_the_turn_as_it_happens() {
        let heard = r#"{"kind":"heard","text":"what's on tomorrow"}"#;
        let holding = r#"{"kind":"state","name":"holding"}"#;
        let tool = r#"{"kind":"tool","name":"calendar","args":"{}"}"#;
        let reply = r#"{"kind":"reply","text":"Two meetings."}"#;
        let speaking = r#"{"kind":"speaking","on":true}"#;

        let v = view(&ai(&[heard, holding, tool]), false, true);
        assert!(shows(&v, "what's on tomorrow") && shows(&v, "Using calendar"));
        let v = view(&ai(&[heard, holding, reply, speaking, r#"{"kind":"said","played_ms":1,"voiced_ms":2}"#]), false, true);
        assert!(shows(&v, "Two meetings."));
        assert_eq!(v.said, Some(0.5));

        let ask = ai(&[r#"{"kind":"state","name":"confirming"}"#, r#"{"kind":"confirm","question":"Close Notepad?"}"#]);
        let v = view(&ask, false, true);
        assert_eq!(v.colour, AMBER);
        assert!(shows(&v, "Close Notepad?") && shows(&v, "yes or no"));

        // Waking her starts again; listening on for a follow-up does not.
        let listening = r#"{"kind":"state","name":"listening"}"#;
        assert_eq!(ai(&[heard, holding, reply, listening]).reply, "Two meetings.");
        assert!(ai(&[heard, holding, reply, r#"{"kind":"state","name":"idle"}"#, listening]).reply.is_empty());

        let v = view(&ai(&[heard, r#"{"kind":"failed","what":"the model"}"#]), false, true);
        assert!(shows(&v, "did not answer"));
    }

    /// Words off means no words of the conversation, in any state, even with
    /// the pointer on it.
    #[test]
    fn with_words_off_it_shows_none() {
        for state in ["idle", "listening", "holding", "confirming"] {
            for speaking in [false, true] {
                let mut a = ai(&[r#"{"kind":"heard","text":"secret"}"#, r#"{"kind":"reply","text":"secret"}"#]);
                a.asking = Some("secret".into());
                a.state = state.into();
                a.speaking = speaking;
                for over in [false, true] {
                    assert!(!shows(&view(&a, over, false), "secret"), "{state} {speaking} {over}");
                }
            }
        }
    }

    /// The fullest it can be still fits the window on every edge, ears and all.
    #[test]
    fn the_fullest_notch_fits_its_window() {
        let long = "word ".repeat(80);
        for state in ["idle", "listening", "holding", "confirming"] {
            for speaking in [false, true] {
                let mut a = ai(&[]);
                (a.heard, a.reply, a.asking) = (long.clone(), long.clone(), Some(long.clone()));
                a.action = Some(Action { name: long.clone(), ok: None });
                (a.state, a.speaking) = (state.into(), speaking);
                let (w, h) = view(&a, true, true).size();
                assert!(w + 20.0 <= CANVAS.0, "{state} is {w} wide");
                assert!(h + 20.0 <= CANVAS.1, "{state} is {h} tall");
            }
        }
    }

    fn picture(a: &Ai, place: Place, over: bool, scale: f32) -> tiny_skia::Pixmap {
        let mut text = Text::new().expect("Archivo loads");
        let info = Info { model: "qwen2.5-1.5b-instruct".into(), hearing: "On this PC", voice: "Kokoro, Heart".into(), servers: 1 };
        let room = (WIDE - 2.0 * PAD) * scale;
        let v = View::new(a, &info, over, true, |s, st| text.width(s, st, scale) <= room);
        let open = over || a.busy() || a.turn.is_some();
        let shape = if open { place.turn(v.size()) } else { LIP };
        let mut p = tiny_skia::Pixmap::new((CANVAS.0 * scale) as u32, (CANVAS.1 * scale) as u32).unwrap();
        let ink = if open { 1.0 } else { 0.0 };
        draw(&mut Pen { p: &mut p, text: &mut text, u: scale, ink }, place, shape, &v, a.live, 1.3);
        p
    }

    /// It touches its own edge, leaves the rest of the window clear so clicks
    /// go through it, and has words on it.
    #[test]
    fn it_is_drawn_against_its_edge_and_clear_elsewhere() {
        let a = ai(&[r#"{"kind":"state","name":"listening"}"#]);
        let (w, h) = (CANVAS.0 as u32, CANVAS.1 as u32);
        for (edge, touching, clear) in [
            (Edge::Top, (w / 2, 0), (w / 2, h - 1)),
            (Edge::Left, (0, h / 2), (w - 1, h / 2)),
            (Edge::Right, (w - 1, h / 2), (0, h / 2)),
        ] {
            let p = picture(&a, Place { edge, along: 0.5 }, false, 1.0);
            let alpha = |(x, y)| p.pixel(x, y).unwrap().alpha();
            assert_eq!(alpha(touching), 255, "{edge:?} does not reach its edge");
            assert_eq!(alpha(clear), 0, "{edge:?} covers what is behind it");
            let ink = p.pixels().iter().filter(|c| c.red() > 200).count();
            assert!(ink > 40, "{edge:?} has {ink} bright pixels");
        }
    }

    /// The thing you can press is the thing you can see: the brightest part of
    /// the header's right end is inside what counts as Settings, and the word
    /// at its left is not.
    #[test]
    fn settings_is_where_it_is_drawn() {
        for edge in [Edge::Top, Edge::Left, Edge::Right] {
            let place = Place { edge, along: 0.5 };
            let a = ai(&[]);
            let p = picture(&a, place, true, 1.0);
            let info = Info { model: "m".into(), ..Info::default() };
            let shape = place.turn(View::new(&a, &info, true, true, |_, _| true).size());
            let (left, top) = corner(edge, shape);
            let bright = |from: f32, to: f32| {
                (from as u32..to as u32)
                    .flat_map(|x| (top as u32..(top + HEAD) as u32).map(move |y| (x, y)))
                    .filter(|&(x, y)| p.pixel(x, y).is_some_and(|c| c.red() > 200))
                    .collect::<Vec<_>>()
            };
            let word = bright(left + WIDE / 2.0, left + WIDE);
            assert!(!word.is_empty(), "{edge:?} does not say Settings");
            assert!(word.iter().all(|&(x, y)| settings_at(place, shape, (x as f32, y as f32))));
            let title = bright(left, left + WIDE / 2.0);
            assert!(title.iter().all(|&(x, y)| !settings_at(place, shape, (x as f32, y as f32))));
        }
    }

    /// Every state as a picture, to look at after changing how it is drawn.
    ///
    ///     cargo test notch_pictures -- --ignored
    #[test]
    #[ignore]
    fn notch_pictures() {
        let out = std::path::Path::new("target/notch");
        std::fs::create_dir_all(out).unwrap();
        let heard = r#"{"kind":"heard","text":"What did I decide about the database for Kortex?"}"#;
        let holding = r#"{"kind":"state","name":"holding"}"#;
        let reply = r#"{"kind":"reply","text":"It is in Neon, in its own project called nexus, in Singapore. It is not shared with Oprevia."}"#;
        let states = [
            ("idle", ai(&[])),
            ("listening", ai(&[r#"{"kind":"state","name":"listening"}"#])),
            ("thinking", ai(&[heard, holding, r#"{"kind":"tool","name":"recall","args":"{}"}"#])),
            ("speaking", ai(&[heard, holding, reply, r#"{"kind":"speaking","on":true}"#, r#"{"kind":"said","played_ms":26,"voiced_ms":42}"#])),
            ("asking", ai(&[r#"{"kind":"state","name":"confirming"}"#, r#"{"kind":"confirm","question":"Close Notepad?"}"#])),
            ("done", ai(&[heard, reply, r#"{"kind":"turn","total_ms":1430,"barged":false}"#])),
        ];
        for (edge, name) in [(Edge::Top, "top"), (Edge::Left, "left"), (Edge::Right, "right")] {
            for (state, a) in &states {
                let p = picture(a, Place { edge, along: 0.5 }, false, 2.0);
                p.save_png(out.join(format!("{name}-{state}.png"))).unwrap();
            }
            let p = picture(&states[5].1, Place { edge, along: 0.5 }, true, 2.0);
            p.save_png(out.join(format!("{name}-open.png"))).unwrap();
        }
    }
}
