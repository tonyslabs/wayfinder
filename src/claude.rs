//! Claude through the Anthropic API: an optional model for the tray's Model menu, billed by use.
//!
//! What it sends: the request, the window's title and its list of controls (their names, kinds
//! and the text in them) and, when that list is not enough, a screenshot of the window. Windows
//! in the `private` list never reach it: they are answered by a local model (see `voice`).
//!
//! The API key is kept in the Windows Credential Manager (`wayfinder-cli cloud key`), never in
//! the settings file; `ANTHROPIC_API_KEY` works too. Wayfinder adds up what each answer cost in
//! `claude_spend.json` and stops asking Claude for the month at `[claude] monthly_limit_usd`.
//! That count is worked out from the token counts the API returns; the account's own prepaid
//! balance is the limit that cannot be passed.
//!
//! The most a question can cost is set aside before it is sent (see [`Ledger`]), so the limit
//! also holds for the ones whose cost is never known: no answer in time, or Wayfinder closed
//! meanwhile. One the user cancels goes on in the background until its cost is known.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anthropic::error::CallError;
use anthropic::types::messages::{
    Base64ImageSource, Base64ImageSourceMediaType, ContentBlockParam, EffortLevel, ImageBlockParam,
    JsonOutputFormat, Message, MessageCreateParams, MessageParam, OutputConfig, StopReason,
    ThinkingConfigAdaptive, ThinkingConfigBetweenTools, ThinkingConfigDisabled,
    ThinkingConfigEnabled, ThinkingConfigParam, Usage,
};
use anyhow::{Context, Result, anyhow, bail};
use log::info;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::clock::Stamp;
use crate::config::{data_dir, replace_file};
use crate::logged;
use crate::platform::secrets;

/// The entry in the Windows Credential Manager that holds the API key.
pub const CREDENTIAL: &str = "Wayfinder/Anthropic API key";

/// A Claude model, ready to answer.
pub struct Claude {
    client: anthropic::Client,
    /// The SDK is asynchronous; Wayfinder's requests run on plain threads and wait here.
    runtime: tokio::runtime::Runtime,
    model: String,
    prices: Prices,
    limit_usd: f64,
    ledger: Ledger,
    /// The saved key it was made with; `None` for one from the environment.
    key: Option<String>,
}

/// How often a question under way looks at whether it was cancelled.
const LOOK_EVERY: Duration = Duration::from_millis(50);
/// The longest wait the API can ask for before the second try; the user is waiting too.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// How long one try may take: the time to read the question, and to write `room` tokens at the
/// pace of the slowest models.
fn time_for(room: i64) -> Duration {
    Duration::from_secs(20 + room.max(0) as u64 / 60)
}

/// US$ per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
}

impl Claude {
    /// `model` is the API's model name, such as `claude-haiku-5-5`; `prices` override the ones
    /// Wayfinder knows (it refuses a model whose price it does not know, so the limit holds).
    pub fn new(model: &str, prices: Option<Prices>, limit_usd: f64) -> Result<Self> {
        let prices = prices.or_else(|| known_prices(model)).with_context(|| {
            format!(
                "Wayfinder does not know what {model} costs: set input_price and output_price \
                     (US$ per million tokens) in its [[models]] entry"
            )
        })?;
        let key = stored_key();
        // No retries of the SDK's own: it also sends again what may have been billed already (a
        // question that got no answer in time).
        let client = match &key {
            Some(key) => anthropic::Client::builder()
                .api_key(key)
                .max_retries(0)
                .build()?,
            None => anthropic::ClientBuilder::from_env()
                .max_retries(0)
                .build()
                .map_err(|_| {
                    anyhow!(
                        "there is no Claude API key: run `wayfinder-cli cloud key` and paste it \
                         (or set ANTHROPIC_API_KEY)"
                    )
                })?,
        };
        Self::with(client, key, model, prices, limit_usd, Ledger::open())
    }

    fn with(
        client: anthropic::Client,
        key: Option<String>,
        model: &str,
        prices: Prices,
        limit_usd: f64,
        ledger: Ledger,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("claude")
            .enable_all()
            .build()?;
        Ok(Self {
            client,
            runtime,
            model: model.to_string(),
            prices,
            limit_usd,
            ledger,
            key,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether another key was saved (or this one deleted) since it was made.
    pub fn key_changed(&self) -> bool {
        stored_key() != self.key
    }

    /// One question: `system`, then `parts` (text, and a PNG screenshot as a `data:` URL, in the
    /// shape the local model server takes), answered as JSON that matches `schema`, in about
    /// `max_tokens`. An answer that needs more comes back as far as it got. Returns as soon as
    /// `cancel` is set.
    pub fn ask(
        &self,
        system: &str,
        parts: &[Value],
        schema: &str,
        think: bool,
        max_tokens: u32,
        cancel: &AtomicBool,
    ) -> Result<String> {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let most_input = most_input_tokens(system, parts, schema);
        let schema: Value = serde_json::from_str(schema).context("the answer's schema")?;
        let mut content: Vec<ContentBlockParam> = Vec::new();
        for part in parts {
            match part["type"].as_str() {
                Some("text") => content.push(part["text"].as_str().unwrap_or_default().into()),
                Some("image_url") => {
                    let url = part["image_url"]["url"].as_str().unwrap_or_default();
                    let data = url
                        .strip_prefix("data:image/png;base64,")
                        .context("only PNG screenshots are sent to Claude")?;
                    let source = Base64ImageSource::builder()
                        .data(data)
                        .media_type(Base64ImageSourceMediaType::Png)
                        .build();
                    content.push(ImageBlockParam::new(source).into());
                }
                other => bail!("a part of the question Claude does not take: {other:?}"),
            }
        }
        // Thinking off answers fastest; a task that asks for thinking gets it.
        let (thinking, low_effort, room) = Quick::for_model(&self.model).ask(think, max_tokens);
        let mut output = OutputConfig::new().format(JsonOutputFormat::new(for_claude(schema)));
        if low_effort {
            output = output.effort(EffortLevel::Low);
        }
        let params =
            MessageCreateParams::new(self.model.as_str(), [MessageParam::user(content)], room)
                .system(system)
                .output_config(output)
                .thinking(thinking);
        let most = cost(&self.model, self.prices, most_input, 0, 0, room as u64);
        let given_up = Arc::new(AtomicBool::new(false));
        let question = Question {
            client: self.client.clone(),
            params,
            limit: time_for(room),
            model: self.model.clone(),
            prices: self.prices,
            aside: self.ledger.set_aside(most, self.limit_usd)?,
            given_up: given_up.clone(),
        };
        let (answered, answer) = mpsc::channel();
        self.runtime.spawn(async move {
            // Nobody listens any more when it was cancelled: its cost is counted all the same.
            let _ = answered.send(question.ask().await);
        });
        let message = loop {
            match answer.recv_timeout(LOOK_EVERY) {
                Ok(message) => break message?,
                Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::Relaxed) => {
                    given_up.store(true, Ordering::Relaxed);
                    info!("cancelled while Claude was being asked");
                    bail!("cancelled");
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("the question to Claude was dropped"),
            }
        };
        match message.stop_reason {
            Some(StopReason::EndTurn) => Ok(message.text()),
            Some(StopReason::Refusal) => bail!("Claude declined to answer"),
            Some(StopReason::MaxTokens) if message.text().is_empty() => {
                bail!("Claude spent all its room thinking and gave no answer")
            }
            Some(StopReason::MaxTokens) => Ok(message.text()),
            // Newer than the SDK's list. What came with it is to be thrown away.
            Some(reason) if reason.as_str() == "schema_enforcement_failed" => {
                bail!("Claude's answer did not have the form asked for: try again")
            }
            other => bail!("Claude stopped early: {other:?}"),
        }
    }
}

/// What the tokens of one question cost: `written` to the API's cache and `read` from it.
fn cost(model: &str, prices: Prices, input: u64, written: u64, read: u64, output: u64) -> f64 {
    let mut prices = prices;
    // Claude Haiku 5.5 costs five times as much for a prompt over 100,000 tokens.
    if is_model(model, HAIKU) && input + written + read > 100_000 {
        prices = Prices {
            input: prices.input * 5.0,
            output: prices.output * 5.0,
        };
    }
    let input = input as f64 + written as f64 * 1.25 + read as f64 * 0.1;
    (input * prices.input + output as f64 * prices.output) / 1_000_000.0
}

/// A question on its way to Claude, with the money set aside for it. It runs on the runtime to its
/// end, also after the user cancelled: the API may bill it either way, and its answer says how
/// much.
struct Question {
    client: anthropic::Client,
    params: MessageCreateParams,
    limit: Duration,
    model: String,
    prices: Prices,
    aside: Aside,
    given_up: Arc<AtomicBool>,
}

impl Question {
    /// Asks, and once more when the first try failed without being billed.
    async fn ask(self) -> Result<Message> {
        let started = Instant::now();
        let mut again = true;
        loop {
            let asked = self
                .client
                .messages()
                .create(&self.params)
                .timeout(self.limit)
                .await;
            let error = match asked {
                Ok(message) => {
                    self.count(&message.usage, started);
                    return Ok(message);
                }
                Err(error) => error,
            };
            if may_be_billed(&error) {
                info!("Claude did not answer and may bill it: counted as the most it can cost");
                return Err(match error {
                    CallError::Timeout(_) => {
                        anyhow!("Claude did not answer within {} s", self.limit.as_secs())
                    }
                    error => anyhow!("Claude: {error}"),
                });
            }
            let wait = match &error {
                CallError::Api(e) if e.is_retryable() => {
                    Some(e.retry_after().unwrap_or(Duration::from_millis(500)))
                }
                e if e.is_connect() => Some(Duration::from_millis(500)),
                _ => None,
            };
            if let Some(wait) = wait.filter(|wait| again && *wait <= LONGEST_WAIT) {
                info!(
                    "asking Claude again in {} ms: {}",
                    wait.as_millis(),
                    logged::unquoted(&error.to_string())
                );
                again = false;
                tokio::time::sleep(wait).await;
                if !self.given_up.load(Ordering::Relaxed) {
                    continue;
                }
            }
            self.aside.give_back();
            return Err(anyhow!("Claude: {error}"));
        }
    }

    /// Counts what an answer cost, whatever it says, in place of what was set aside for it.
    fn count(&self, usage: &Usage, started: Instant) {
        let tokens = |n: i64| n.max(0) as u64;
        let (input, output) = (tokens(usage.input_tokens), tokens(usage.output_tokens));
        let cost = cost(
            &self.model,
            self.prices,
            input,
            tokens(usage.cache_creation_input_tokens.unwrap_or(0)),
            tokens(usage.cache_read_input_tokens.unwrap_or(0)),
            output,
        );
        self.aside
            .settle(&self.model, cost, input, output, started.elapsed());
    }
}

/// Whether a question that failed can have been billed all the same: it reached the API, and no
/// error came back from it.
fn may_be_billed(error: &CallError) -> bool {
    match error {
        CallError::Api(e) => e.status().is_success() || gave_up_waiting(e.status().as_u16()),
        CallError::Request(_) => false,
        e => !e.is_connect(),
    }
}

/// The statuses of a server on the way that stopped waiting for the model: it may have answered,
/// and been billed, all the same.
pub(crate) fn gave_up_waiting(status: u16) -> bool {
    matches!(status, 408 | 504 | 524)
}

/// Where what the paid models cost is kept, `claude_spend.json`; another file in the tests.
///
/// The most a question can cost is set aside in it before the question is sent, and what it did
/// cost takes its place once the answer says so. What never gets an answer stays counted: the
/// limit holds even when the cost is not known.
#[derive(Debug, Clone)]
pub(crate) struct Ledger(pub(crate) PathBuf);

impl Ledger {
    pub(crate) fn open() -> Self {
        Self(data_dir().unwrap_or_default().join("claude_spend.json"))
    }

    /// The count of the month under way. A file that is there and cannot be read is an error, not
    /// a month without a cent spent.
    pub(crate) fn load(&self) -> Result<Spend> {
        let saved: Spend = match std::fs::read_to_string(&self.0) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Spend::default(),
            read => read
                .map_err(anyhow::Error::from)
                .and_then(|text| Ok(serde_json::from_str(&text)?))
                .with_context(|| {
                    format!(
                        "what the paid models cost this month cannot be read, so the limit cannot \
                         be kept: mend or delete {}",
                        self.0.display()
                    )
                })?,
        };
        let month = Stamp::now().month();
        if saved.month == month {
            return Ok(saved);
        }
        Ok(Spend {
            month,
            ..Spend::default()
        })
    }

    /// Sets aside `most` US$ for a question about to be sent; an error when the month's `limit`
    /// has no room for it.
    pub(crate) fn set_aside(&self, most: f64, limit: f64) -> Result<Aside> {
        let spend = self.change(|spend| {
            if spend.usd >= limit {
                bail!(
                    "the paid models have used this month's limit (US${:.2} of US${limit:.2}, \
                         [claude] monthly_limit_usd): choose a local model in the menu",
                    spend.usd
                );
            }
            if spend.usd + most > limit {
                bail!(
                    "this question can cost up to US${most:.4}, more than what is left of this \
                         month's limit (US${:.4} of US${limit:.2}, [claude] monthly_limit_usd): \
                         choose a local model in the menu",
                    limit - spend.usd
                );
            }
            spend.usd += most;
            Ok(())
        })?;
        Ok(Aside {
            ledger: self.clone(),
            month: spend.month,
            usd: most,
        })
    }

    /// Reads the count, changes it and writes it, one at a time: the tray and the terminal can
    /// ask at once, and a question the user cancelled ends while the next one is asked.
    fn change(&self, change: impl FnOnce(&mut Spend) -> Result<()>) -> Result<Spend> {
        if let Some(dir) = self.0.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let one_at_a_time = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.with_extension("lock"))?;
        one_at_a_time.lock()?;
        let mut spend = self.load()?;
        change(&mut spend)?;
        replace_file(&self.0, serde_json::to_string_pretty(&spend)?)?;
        Ok(spend)
    }
}

/// The money set aside for a question. Dropped without a word, it stays counted: what the
/// question cost is not known.
#[derive(Debug)]
pub(crate) struct Aside {
    ledger: Ledger,
    month: String,
    usd: f64,
}

impl Aside {
    /// `model` answered: `cost` takes the place of what was set aside.
    pub(crate) fn settle(&self, model: &str, cost: f64, input: u64, output: u64, took: Duration) {
        let counted = self.replace_with(cost, |spend| {
            spend.requests += 1;
            spend.input_tokens += input;
            spend.output_tokens += output;
        });
        if let Some(spend) = counted {
            info!(
                "{model}: {input} tokens in, {output} out, US${cost:.5} ({}/month: US${:.5}), {} ms",
                spend.month,
                spend.usd,
                took.as_millis()
            );
        }
    }

    /// The question was not billed: what was set aside for it is free again.
    pub(crate) fn give_back(&self) {
        self.replace_with(0.0, |_| {});
    }

    fn replace_with(&self, cost: f64, also: impl FnOnce(&mut Spend)) -> Option<Spend> {
        self.ledger
            .change(|spend| {
                // A month that ended meanwhile took what was set aside with it.
                if spend.month == self.month {
                    spend.usd = (spend.usd - self.usd).max(0.0);
                }
                spend.usd += cost;
                also(spend);
                Ok(())
            })
            .map_err(|e| log::warn!("could not save what the paid models cost: {e:#}"))
            .ok()
    }
}

/// The most tokens one picture takes, on the models that see it at full size.
const PICTURE_TOKENS: u64 = 4_784;

/// What the API adds to a question of its own, such as the instructions that keep an answer to its
/// schema.
const ADDED_TOKENS: u64 = 500;

/// The most tokens a question can take, for when nothing says how many it took: one for every
/// two bytes of its text (they are three or four letters long in most), and a whole picture's
/// for each picture.
pub(crate) fn most_input_tokens(system: &str, parts: &[Value], schema: &str) -> u64 {
    let mut text = system.len() + schema.len();
    let mut pictures = 0;
    for part in parts {
        match part["text"].as_str() {
            Some(t) => text += t.len(),
            None => pictures += 1,
        }
    }
    text as u64 / 2 + pictures * PICTURE_TOKENS + ADDED_TOKENS
}

/// How a model answers without thinking, which differs between models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quick {
    /// `thinking: disabled`, at low effort.
    Off,
    /// `thinking: disabled`, for a model that does not take an effort. It thinks only within a
    /// budget, too.
    OffPlain,
    /// `thinking: between_tools`: Claude Sonnet 5.5 refuses `disabled` and takes this instead.
    BetweenTools,
    /// A model that cannot turn thinking off, or one Wayfinder does not know: adaptive at low
    /// effort, which all the newer ones take. (`disabled` is an error there, and so every
    /// question would be.)
    ThinkLittle,
}

/// What Wayfinder knows of each model: how to ask it not to think, and its prices in US$ per
/// million tokens, in and out.
const MODELS: &[(&str, Quick, f64, f64)] = &[
    ("claude-opus-5-6", Quick::ThinkLittle, 4.0, 20.0),
    ("claude-opus-5-5", Quick::ThinkLittle, 4.0, 20.0),
    ("claude-opus-5", Quick::Off, 5.0, 25.0),
    ("claude-opus-4-8", Quick::Off, 5.0, 25.0),
    ("claude-opus-4-7", Quick::Off, 5.0, 25.0),
    ("claude-opus-4-6", Quick::Off, 5.0, 25.0),
    ("claude-sonnet-5-6", Quick::ThinkLittle, 2.0, 10.0),
    ("claude-sonnet-5-5", Quick::BetweenTools, 2.0, 10.0),
    ("claude-sonnet-5", Quick::Off, 2.0, 10.0),
    ("claude-sonnet-4-6", Quick::Off, 3.0, 15.0),
    // Five times as much for a prompt over 100,000 tokens (see `cost`).
    (HAIKU, Quick::Off, 0.10, 0.50),
    ("claude-haiku-4-5", Quick::OffPlain, 1.0, 5.0),
    ("claude-fable-5-2", Quick::ThinkLittle, 8.0, 40.0),
    ("claude-fable-5-1", Quick::ThinkLittle, 10.0, 50.0),
    ("claude-fable-5", Quick::ThinkLittle, 10.0, 50.0),
];
const HAIKU: &str = "claude-haiku-5-5";

/// Whether `model` is `id` itself or a dated version of it (`claude-haiku-4-5-20251001`), and not
/// another model whose name starts the same (`claude-opus-5` and `claude-opus-5-6`).
fn is_model(model: &str, id: &str) -> bool {
    match model.strip_prefix(id) {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('-')
            .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

impl Quick {
    fn for_model(model: &str) -> Self {
        MODELS
            .iter()
            .find(|(id, ..)| is_model(model, id))
            .map_or(Quick::ThinkLittle, |(_, quick, ..)| *quick)
    }

    /// How a question is asked: the thinking setting, whether to ask for low effort, and the room
    /// in tokens: for an answer of `max_tokens`, and for what the model thinks, which takes from
    /// it too.
    fn ask(self, think: bool, max_tokens: u32) -> (ThinkingConfigParam, bool, i64) {
        let answer = i64::from(max_tokens).max(1024);
        match self {
            Quick::OffPlain if think => (
                ThinkingConfigEnabled::new(2048).into(),
                false,
                answer + 2048,
            ),
            _ if think => (ThinkingConfigAdaptive::new().into(), false, answer + 6144),
            // Low effort: terser answers, which is all a step needs.
            Quick::Off => (ThinkingConfigDisabled::new().into(), true, answer),
            Quick::OffPlain => (ThinkingConfigDisabled::new().into(), false, answer),
            Quick::BetweenTools => (ThinkingConfigBetweenTools::new().into(), false, answer),
            Quick::ThinkLittle => (ThinkingConfigAdaptive::new().into(), true, answer + 3072),
        }
    }
}

/// The prices Wayfinder knows, in US$ per million tokens (prompts up to 100,000 tokens).
pub fn known_prices(model: &str) -> Option<Prices> {
    let (.., input, output) = *MODELS.iter().find(|(id, ..)| is_model(model, id))?;
    Some(Prices { input, output })
}

/// What Claude cost this month.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Spend {
    /// `2026-12`: a new month starts again from zero.
    pub month: String,
    pub usd: f64,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Spend {
    pub fn load() -> Result<Self> {
        Ledger::open().load()
    }
}

/// The local model server's schema, made acceptable to the API (which answers 400 to what it
/// does not support): no numeric or array-length limits (Wayfinder checks those itself),
/// `additionalProperties: false` on every object, and a task step's element name as plain text
/// instead of the list of the window's names. That keeps the schema the same on every step, so
/// the API compiles it once and keeps it for a day instead of compiling a new one each step.
pub fn for_claude(schema: Value) -> Value {
    match schema {
        Value::Object(object) => {
            let names_or_null = object
                .get("anyOf")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.len() == 2
                        && a.iter().any(|b| b.get("enum").is_some())
                        && a.iter()
                            .any(|b| b.get("type") == Some(&Value::from("null")))
                });
            if names_or_null {
                return serde_json::json!({ "type": ["string", "null"] });
            }
            let mut out = Map::new();
            for (key, value) in object {
                match key.as_str() {
                    "minimum" | "maximum" | "maxItems" | "minLength" | "maxLength" => {}
                    "minItems" if value.as_u64().is_some_and(|n| n > 1) => {}
                    _ => {
                        out.insert(key, for_claude(value));
                    }
                }
            }
            if out.contains_key("properties") {
                out.insert("additionalProperties".into(), Value::Bool(false));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(for_claude).collect()),
        other => other,
    }
}

/// The key saved with `store_key`, if any.
pub fn stored_key() -> Option<String> {
    read_credential(CREDENTIAL)
}

/// A secret kept under `target`, if there is one.
pub(crate) fn read_credential(target: &str) -> Option<String> {
    // The tests run on the user's own PC: they never look at the keys kept there.
    if cfg!(test) {
        return None;
    }
    secrets::read(target)
}

/// Whether the text, without the spaces around it, has the shape of an Anthropic API key.
pub fn looks_like_key(text: &str) -> bool {
    let key = text.trim();
    key.starts_with("sk-ant-") && !key.chars().any(char::is_whitespace) && key.len() >= 40
}

/// Saves the API key, for this user only.
pub fn store_key(key: &str) -> Result<()> {
    if !looks_like_key(key) {
        bail!("that does not look like an Anthropic API key (they start with sk-ant-)");
    }
    write_credential(CREDENTIAL, key.trim())
}

/// Keeps a secret under `target`, for this user only.
pub(crate) fn write_credential(target: &str, secret: &str) -> Result<()> {
    secrets::write(target, secret)
}

/// Deletes the saved key; false when there was none.
pub fn forget_key() -> bool {
    delete_credential(CREDENTIAL)
}

/// Deletes a secret; false when there was none.
pub(crate) fn delete_credential(target: &str) -> bool {
    secrets::delete(target)
}

/// The API key on the clipboard, if that is what it holds; the clipboard is then emptied so the
/// key does not linger. Anything else is left where it was.
pub fn take_key_from_clipboard() -> Option<String> {
    secrets::take_clipboard(looks_like_key).map(|key| key.trim().to_string())
}

/// One line typed or pasted in the console without showing it on screen, for the API key.
pub fn read_hidden_line() -> Result<String> {
    secrets::read_hidden_line()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn each_model_is_asked_not_to_think_in_the_way_it_takes() {
        for (model, quick) in [
            ("claude-haiku-5-5", Quick::Off),
            ("claude-sonnet-5", Quick::Off),
            ("claude-opus-5", Quick::Off),
            ("claude-opus-4-8", Quick::Off),
            ("claude-haiku-4-5-20251001", Quick::OffPlain),
            ("claude-sonnet-5-5", Quick::BetweenTools),
            ("claude-sonnet-5-6", Quick::ThinkLittle),
            ("claude-opus-5-5", Quick::ThinkLittle),
            ("claude-opus-5-6", Quick::ThinkLittle),
            ("claude-fable-5-2", Quick::ThinkLittle),
            // Not known: the setting all the newer ones take.
            ("claude-mythos-5-2", Quick::ThinkLittle),
            ("claude-opus-6", Quick::ThinkLittle),
            ("claude-sonnet-5-7", Quick::ThinkLittle),
        ] {
            assert_eq!(Quick::for_model(model), quick, "{model}");
        }
    }

    /// The question as it is sent: thinking, effort and room.
    fn sent(model: &str, think: bool) -> Value {
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = bodies.clone();
        let url = crate::stub::serve(move |asked, out| {
            keep.lock().unwrap().push(asked.body.clone());
            crate::stub::json(out, 200, ANSWER);
        });
        let client = anthropic::Client::builder()
            .api_key("not a real key")
            .base_url(url)
            .max_retries(0)
            .build()
            .unwrap();
        let prices = known_prices(model).unwrap();
        let folder = crate::stub::folder(&format!("sent-{model}-{think}"));
        let ledger = Ledger(folder.join("spend.json"));
        let claude = Claude::with(client, None, model, prices, 5.0, ledger).unwrap();
        let hi = [json!({ "type": "text", "text": "hi" })];
        claude
            .ask(
                "system",
                &hi,
                "{}",
                think,
                if think { 2048 } else { 160 },
                &AtomicBool::new(false),
            )
            .unwrap();
        let body: Value = serde_json::from_str(&bodies.lock().unwrap()[0]).unwrap();
        json!([
            body["thinking"]["type"],
            body["output_config"]["effort"],
            body["max_tokens"]
        ])
    }

    #[test]
    fn thinking_goes_as_each_model_takes_it_and_leaves_room_for_the_answer() {
        let quick = |model| sent(model, false);
        assert_eq!(quick("claude-haiku-5-5"), json!(["disabled", "low", 1024]));
        assert_eq!(quick("claude-haiku-4-5"), json!(["disabled", null, 1024]));
        assert_eq!(
            quick("claude-sonnet-5-5"),
            json!(["between_tools", null, 1024])
        );
        assert_eq!(quick("claude-sonnet-5-6"), json!(["adaptive", "low", 4096]));
        assert_eq!(quick("claude-opus-5-6"), json!(["adaptive", "low", 4096]));
        let think = |model| sent(model, true);
        assert_eq!(think("claude-opus-5-6"), json!(["adaptive", null, 8192]));
        assert_eq!(think("claude-haiku-4-5"), json!(["enabled", null, 4096]));
    }
    use serde_json::json;

    #[test]
    fn schemas_lose_what_the_api_refuses() {
        let point = json!({
            "type": "object",
            "properties": {
                "point": {
                    "type": ["array", "null"],
                    "items": { "type": "integer", "minimum": 0, "maximum": 1000 },
                    "minItems": 2,
                    "maxItems": 2
                },
                "reply": { "type": "string" }
            },
            "required": ["point", "reply"]
        });
        assert_eq!(
            for_claude(point),
            json!({
                "type": "object",
                "properties": {
                    "point": { "type": ["array", "null"], "items": { "type": "integer" } },
                    "reply": { "type": "string" }
                },
                "required": ["point", "reply"],
                "additionalProperties": false
            })
        );
    }

    #[test]
    fn a_step_names_its_element_in_plain_text() {
        let step: Value = serde_json::from_str(
            r#"{"type":"object","properties":{"reply":{"type":"string"},"action":{"enum":["click","type","press","done","stop"]},"name":{"anyOf":[{"enum":["Seven","Plus"]},{"type":"null"}]},"text":{"type":"string"}},"required":["reply","action","name","text"]}"#,
        )
        .unwrap();
        let fixed = for_claude(step);
        assert_eq!(
            fixed["properties"]["name"],
            json!({ "type": ["string", "null"] })
        );
        assert_eq!(
            fixed["properties"]["action"]["enum"],
            json!(["click", "type", "press", "done", "stop"])
        );
        assert_eq!(fixed["additionalProperties"], json!(false));
        // The order of the properties is kept: what the step is comes before the action.
        let keys: Vec<&String> = fixed["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["reply", "action", "name", "text"]);
    }

    const ANSWER: &str = r#"{"id":"msg_1","type":"message","role":"assistant",
        "model":"claude-haiku-5-5","content":[{"type":"text","text":"{\"reply\":\"ok\"}"}],
        "stop_reason":"end_turn","stop_sequence":null,
        "usage":{"input_tokens":1000,"output_tokens":100}}"#;
    const BUSY: &str = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    /// 1,000 tokens in at US$1 and 100 out at US$10 per million.
    const COST: f64 = 0.002;

    /// A Claude that asks a server on this PC, with a count of its own. `answers` come one after
    /// the other: a status, a body and how long it takes. The number says how many were asked.
    fn stub(
        name: &str,
        limit_usd: f64,
        answers: &'static [(u16, &'static str, u64)],
    ) -> (Claude, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let url = crate::stub::serve(move |asked, out| {
            assert!(asked.head.starts_with("post /v1/messages"));
            let i = count.fetch_add(1, Ordering::Relaxed);
            let (status, body, ms) = answers[i.min(answers.len() - 1)];
            std::thread::sleep(Duration::from_millis(ms));
            crate::stub::json(out, status, body);
        });
        let client = anthropic::Client::builder()
            .api_key("not a real key")
            .base_url(url)
            .max_retries(0)
            .build()
            .unwrap();
        let prices = Prices {
            input: 1.0,
            output: 10.0,
        };
        let ledger = Ledger(crate::stub::folder(name).join("spend.json"));
        let claude =
            Claude::with(client, None, "claude-haiku-5-5", prices, limit_usd, ledger).unwrap();
        (claude, asked)
    }

    fn ask(claude: &Claude, cancel: &AtomicBool) -> Result<String> {
        let hi = [json!({ "type": "text", "text": "hi" })];
        let schema = r#"{"type":"object","properties":{"reply":{"type":"string"}}}"#;
        claude.ask("system", &hi, schema, false, 100, cancel)
    }

    fn spent(claude: &Claude) -> Spend {
        claude.ledger.load().unwrap()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn an_answer_is_counted_at_its_cost() {
        let (claude, asked) = stub("claude-cost", 5.0, &[(200, ANSWER, 0)]);
        let never = AtomicBool::new(false);
        assert_eq!(ask(&claude, &never).unwrap(), r#"{"reply":"ok"}"#);
        let spend = spent(&claude);
        assert!(near(spend.usd, COST), "{spend:?}");
        assert_eq!(
            (spend.requests, spend.input_tokens, spend.output_tokens),
            (1, 1000, 100)
        );
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_cancelled_question_returns_at_once_and_its_cost_is_counted_later() {
        let (claude, asked) = stub("claude-cancel", 5.0, &[(200, ANSWER, 1500)]);
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::Relaxed);
            });
            assert!(ask(&claude, &cancel).is_err());
        });
        assert!(started.elapsed() < Duration::from_millis(1200));
        // Until the answer says what it cost, the most it can be is set aside.
        let held = spent(&claude);
        assert!(held.usd > COST && held.requests == 0, "{held:?}");
        while spent(&claude).requests == 0 && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(near(spent(&claude).usd, COST), "{:?}", spent(&claude));
        // Cancelled before it was asked: nothing is sent.
        assert!(ask(&claude, &cancel).is_err());
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_busy_api_is_asked_once_more_and_costs_nothing() {
        let never = AtomicBool::new(false);
        let (claude, asked) = stub("claude-busy", 5.0, &[(529, BUSY, 0), (200, ANSWER, 0)]);
        assert!(ask(&claude, &never).is_ok());
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        assert!(near(spent(&claude).usd, COST));

        let (claude, asked) = stub("claude-down", 5.0, &[(529, BUSY, 0)]);
        assert!(ask(&claude, &never).is_err());
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        assert!(near(spent(&claude).usd, 0.0), "{:?}", spent(&claude));
    }

    #[test]
    fn no_answer_in_time_is_not_asked_again_and_stays_counted() {
        let (claude, asked) = stub("claude-slow", 5.0, &[(200, ANSWER, 3000)]);
        let question = Question {
            client: claude.client.clone(),
            params: MessageCreateParams::new("claude-haiku-5-5", [MessageParam::user("hi")], 100),
            limit: Duration::from_millis(300),
            model: claude.model.clone(),
            prices: claude.prices,
            aside: claude.ledger.set_aside(0.5, 5.0).unwrap(),
            given_up: Arc::new(AtomicBool::new(false)),
        };
        let error = claude.runtime.block_on(question.ask()).unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert!(near(spent(&claude).usd, 0.5), "{:?}", spent(&claude));
    }

    #[test]
    fn a_question_that_could_pass_the_limit_is_not_sent() {
        // It costs US$0.002, but can cost up to 1,024 tokens out: US$0.01.
        let (claude, asked) = stub("claude-limit", 0.005, &[(200, ANSWER, 0)]);
        let error = ask(&claude, &AtomicBool::new(false)).unwrap_err();
        assert!(error.to_string().contains("limit"), "{error}");
        assert_eq!(asked.load(Ordering::Relaxed), 0);
        assert!(near(spent(&claude).usd, 0.0));
    }

    #[test]
    fn the_count_survives_questions_at_once_and_a_new_month() {
        let ledger = Ledger(crate::stub::folder("ledger").join("spend.json"));
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for i in 0..5 {
                        let aside = ledger.set_aside(0.5, 100.0).unwrap();
                        if i % 2 == 0 {
                            aside.settle("m", 0.25, 10, 1, Duration::ZERO);
                        } else {
                            aside.give_back();
                        }
                    }
                });
            }
        });
        let spend = ledger.load().unwrap();
        assert_eq!((spend.requests, spend.input_tokens), (12, 120));
        assert!(near(spend.usd, 3.0), "{spend:?}");

        // Last month's count, and money set aside in it: the new one starts from zero.
        let old = Aside {
            ledger: ledger.clone(),
            month: "2001-01".into(),
            usd: 9.0,
        };
        let saved = r#"{"month":"2001-01","usd":9.0,"requests":7}"#;
        std::fs::write(&ledger.0, saved).unwrap();
        assert!(near(ledger.load().unwrap().usd, 0.0));
        old.settle("m", 0.25, 10, 1, Duration::ZERO);
        assert!(near(ledger.load().unwrap().usd, 0.25));
    }

    #[test]
    fn a_count_that_cannot_be_read_is_not_a_month_without_spending() {
        let ledger = Ledger(crate::stub::folder("ledger-broken").join("spend.json"));
        std::fs::write(&ledger.0, "{ \"month\": \"20").unwrap();
        assert!(ledger.load().is_err());
        assert!(ledger.set_aside(0.1, 5.0).is_err());
        assert_eq!(
            std::fs::read_to_string(&ledger.0).unwrap(),
            "{ \"month\": \"20"
        );
    }

    #[test]
    fn prices_are_known_for_the_current_models() {
        let known = |model| known_prices(model).map(|p| (p.input, p.output));
        assert_eq!(known("claude-haiku-5-5"), Some((0.10, 0.50)));
        assert_eq!(known("claude-haiku-4-5-20251001"), Some((1.0, 5.0)));
        assert_eq!(known("claude-sonnet-5-6"), Some((2.0, 10.0)));
        assert_eq!(known("claude-opus-5-6"), Some((4.0, 20.0)));
        assert_eq!(known("claude-opus-5"), Some((5.0, 25.0)));
        assert_eq!(known("claude-fable-5-2"), Some((8.0, 40.0)));
        assert_eq!(known("claude-fable-5"), Some((10.0, 50.0)));
        // A model of another version is not the one its name starts with.
        assert_eq!(known("claude-opus-5-7"), None);
        assert_eq!(known("claude-sonnet-5-preview"), None);
        assert_eq!(known("claude-something-else"), None);
    }

    #[test]
    fn a_long_prompt_costs_claude_haiku_5_5_five_times_as_much() {
        let of = |model, input| cost(model, known_prices(model).unwrap(), input, 0, 0, 1000);
        assert!(near(of("claude-haiku-5-5", 100_000), 0.0105));
        assert!(near(of("claude-haiku-5-5", 200_000), 0.1025));
        assert!(near(of("claude-haiku-4-5", 200_000), 0.205));
    }

    #[test]
    fn keys_are_checked_before_saving() {
        assert!(store_key("not a key").is_err());
        assert!(store_key("sk-ant-short").is_err());
        let fake = format!("sk-ant-test-{}", "x".repeat(40));
        assert!(looks_like_key(&format!("  {fake}\r\n")));
        assert!(!looks_like_key(&format!("{fake} and more")));
        assert!(!looks_like_key("wayfinder-cli cloud key"));
    }
}
