use std::{
	collections::{BTreeMap, HashMap},
	convert::Infallible,
	time::{SystemTime, UNIX_EPOCH},
};

use clap::Args;
use color_eyre::eyre::{Context, Result, bail, eyre};
use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use social_networks_utils::{
	db::Database,
	utils::{btc_price, format_num_with_thousands},
};
use tokio::time;
use tracing::{error, info, instrument, warn};
use v_utils::{Timeframe, macros::MyConfigPrimitives};

use crate::{
	client::{AdapterError, Client as AdapterClient},
	telegram_dms::TelegramConfig,
	telegram_notifier::TelegramNotifier,
	twitter::{TwitterConfig, TwitterOauthConfig},
};

const SURFACE: &str = "twitter_schedule";
type HmacSha1 = Hmac<Sha1>;

#[derive(Args)]
pub struct TwitterScheduleArgs {}
#[derive(Clone, Debug, MyConfigPrimitives)]
pub struct TwitterPollConfig {
	pub text: String,
	pub duration_hours: u32,
	pub schedule_every: Timeframe,
	#[serde(default = "__default_num_of_retries")]
	pub num_of_retries: u8,
}

pub struct TwitterSchedule {
	twitter_config: TwitterConfig,
	notifier: TelegramNotifier,
}
impl TwitterSchedule {
	pub fn new(twitter_config: TwitterConfig, telegram_config: TelegramConfig) -> Self {
		Self {
			twitter_config,
			notifier: TelegramNotifier::new(telegram_config),
		}
	}
}

fn __default_num_of_retries() -> u8 {
	3
}

impl AdapterClient for TwitterSchedule {
	fn surface(&self) -> &'static str {
		SURFACE
	}

	async fn listen(&mut self) -> Result<Infallible, AdapterError> {
		println!("Twitter Schedule: Starting scheduled poll posting...");
		match schedule_sentiment_poll(&self.twitter_config, &self.notifier).await {
			Err(ScheduleError::Auth(detail)) => Err(AdapterError::Auth { surface: SURFACE, detail }),
			Err(ScheduleError::Depleted(detail)) => unreachable!("a depleted slot is skipped where it is raised: {detail}"),
			Err(ScheduleError::Unhandled(detail)) => Err(AdapterError::Unhandled { surface: SURFACE, detail }),
		}
	}
}

#[derive(Debug)]
enum ScheduleError {
	/// The API credits are depleted: no retry can post until more are bought.
	Depleted(String),
	Auth(String),
	Unhandled(String),
}

impl From<color_eyre::eyre::Report> for ScheduleError {
	fn from(e: color_eyre::eyre::Report) -> Self {
		ScheduleError::Unhandled(format!("{e:#}"))
	}
}

/// Posts sentiment polls `schedule_every` after the last attempt on record, so a restart never posts early.
#[instrument(skip_all)]
async fn schedule_sentiment_poll(twitter_config: &TwitterConfig, notifier: &TelegramNotifier) -> Result<Infallible, ScheduleError> {
	let poll_config = twitter_config
		.poll
		.as_ref()
		.ok_or_else(|| ScheduleError::Unhandled("twitter.poll config not found".to_string()))?;
	let db = Database::try_new().await?;

	let schedule_duration = poll_config.schedule_every.duration();
	info!("schedule_interval={schedule_duration:?} retries={}", poll_config.num_of_retries);
	println!("Schedule interval: {schedule_duration:?}");

	//LOOP: daemon - runs until process termination
	loop {
		if let Some(last) = db.last_twitter_schedule_attempt().await? {
			let next = last.checked_add(schedule_duration).wrap_err("next attempt past jiff's range")?;
			let wait = Timestamp::now().duration_until(next);
			info!("last_attempt={last} next={next}");
			println!("Next poll: {next}");
			if wait.is_positive() {
				time::sleep(wait.unsigned_abs()).await;
			}
		}

		info!("cycle_start");
		println!("\n[{}] Starting poll posting cycle", Timestamp::now());

		for attempt in 1..=poll_config.num_of_retries {
			let row = db.begin_twitter_schedule_attempt().await?;
			match post_poll(twitter_config).await {
				Ok(tweet_id) => {
					db.finish_twitter_schedule_attempt(row, Ok(&tweet_id)).await?;
					info!("post_success attempt={attempt}");
					println!("✓ Poll posted successfully");
					break;
				}
				Err(ScheduleError::Auth(detail)) => {
					db.finish_twitter_schedule_attempt(row, Err(&detail)).await?;
					return Err(ScheduleError::Auth(detail));
				}
				Err(ScheduleError::Depleted(detail)) => {
					db.finish_twitter_schedule_attempt(row, Err(&detail)).await?;
					notifier.report_recoverable(SURFACE, &format!("credits depleted, this slot's poll is skipped: {detail}")).await;
					break;
				}
				Err(ScheduleError::Unhandled(e)) => {
					db.finish_twitter_schedule_attempt(row, Err(&e)).await?;
					if attempt == poll_config.num_of_retries {
						error!("post_failed attempt={attempt}/{} error={e}", poll_config.num_of_retries);
						println!("✗ Failed to post poll: {e}");
					} else {
						warn!("post_failed attempt={attempt}/{} error={e}", poll_config.num_of_retries);
					}
				}
			}
		}
	}
}

#[instrument(skip(twitter_config))]
async fn post_poll(twitter_config: &TwitterConfig) -> Result<String, ScheduleError> {
	let oauth = twitter_config
		.oauth
		.as_ref()
		.ok_or_else(|| ScheduleError::Unhandled("twitter.oauth config not found".to_string()))?;
	let poll_config = twitter_config
		.poll
		.as_ref()
		.ok_or_else(|| ScheduleError::Unhandled("twitter.poll config not found".to_string()))?;

	info!("account={}", oauth.acc_username);
	println!("Posting poll from account: {}", oauth.acc_username);

	let (tweet_text, poll_options) = parse_poll_text_async(&poll_config.text, poll_config).await?;
	let duration_minutes = poll_config.duration_hours * 60;

	let request = CreateTweetRequest {
		text: tweet_text,
		poll: Some(PollOptions {
			duration_minutes,
			options: poll_options,
		}),
	};

	let response = post_tweet(oauth, &request).await?;

	info!("posted tweet_id={} text={}", response.data.id, response.data.text);
	println!("Tweet ID: {}", response.data.id);

	Ok(response.data.id)
}

/// OAuth 1.0a `Authorization` for a POST whose payload is a JSON body — which is therefore not part
/// of the signature base string, leaving the oauth parameters as the whole of it.
pub(crate) fn oauth_header(url: &str, oauth: &TwitterOauthConfig) -> Result<String> {
	let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().to_string();
	let nonce: String = rand::rng().sample_iter(rand::distr::Alphanumeric).take(32).map(char::from).collect();

	let mut oauth_params = BTreeMap::new();
	oauth_params.insert("oauth_consumer_key", oauth.api_key.as_str());
	oauth_params.insert("oauth_nonce", &nonce);
	oauth_params.insert("oauth_signature_method", "HMAC-SHA1");
	oauth_params.insert("oauth_timestamp", &timestamp);
	oauth_params.insert("oauth_token", oauth.access_token.as_str());
	oauth_params.insert("oauth_version", "1.0");

	let param_string = oauth_params
		.iter()
		.map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
		.collect::<Vec<_>>()
		.join("&");
	let signature_base = format!("POST&{}&{}", percent_encode(url), percent_encode(&param_string));
	let signing_key = format!("{}&{}", percent_encode(&oauth.api_key_secret), percent_encode(&oauth.access_token_secret));

	let mut mac = HmacSha1::new_from_slice(signing_key.as_bytes()).map_err(|e| eyre!("Failed to create HMAC: {e}"))?;
	mac.update(signature_base.as_bytes());
	let signature = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, mac.finalize().into_bytes());

	let mut auth_header_params = oauth_params.clone();
	auth_header_params.insert("oauth_signature", &signature);
	Ok(format!(
		"OAuth {}",
		auth_header_params.iter().map(|(k, v)| format!(r#"{}="{}""#, k, percent_encode(v))).collect::<Vec<_>>().join(", ")
	))
}

#[instrument(skip_all)]
async fn post_tweet(oauth: &TwitterOauthConfig, tweet: &CreateTweetRequest) -> Result<CreateTweetResponse, ScheduleError> {
	let url = "https://api.twitter.com/2/tweets";

	let client = reqwest::Client::new();
	let response = client
		.post(url)
		.header("Authorization", oauth_header(url, oauth)?)
		.header("Content-Type", "application/json")
		.json(tweet)
		.send()
		.await
		.context("Failed to send tweet request")?;

	let status = response.status();
	let response_text = response.text().await.context("Failed to read response body")?;

	if !status.is_success() {
		return Err(status_error(status.as_u16(), format!("Twitter API error (status {status}): {response_text}")));
	}

	let tweet_response: CreateTweetResponse = serde_json::from_str(&response_text).context("Failed to parse tweet response")?;

	Ok(tweet_response)
}

fn status_error(status: u16, detail: String) -> ScheduleError {
	match status {
		401 | 403 => ScheduleError::Auth(detail),
		402 => ScheduleError::Depleted(detail),
		_ => ScheduleError::Unhandled(detail),
	}
}

/// Variables provider with lazy async evaluation
#[derive(Debug)]
struct VariableProvider {
	config: TwitterPollConfig,
}
impl VariableProvider {
	async fn btc_price(&self) -> Result<String> {
		let price = btc_price(self.config.num_of_retries).await?;
		let rounded_to_100 = ((price + 50) / 100) * 100;
		let s = format_num_with_thousands(rounded_to_100, ",");

		Ok(s)
	}

	async fn date(&self) -> Result<String> {
		let now = Timestamp::now();
		let zoned = now.to_zoned(jiff::tz::TimeZone::UTC);
		let date_str = zoned.to_string();
		Ok(date_str)
	}

	#[instrument(skip(self))]
	async fn resolve(&self, variable_name: &str) -> Result<String> {
		match variable_name {
			"btc_price" => self.btc_price().await,
			"date" => self.date().await,
			_ => Err(eyre!("Unknown variable: {variable_name}")),
		}
	}
}

/// Extract variable names from text (finds all ${var_name} patterns)
fn extract_variable_names(text: &str) -> Vec<String> {
	let mut variables = Vec::new();
	let mut chars = text.chars().peekable();

	while let Some(ch) = chars.next() {
		if ch == '$' && chars.peek() == Some(&'{') {
			chars.next(); // consume '{'
			let mut var_name = String::new();
			while let Some(&c) = chars.peek() {
				if c == '}' {
					chars.next(); // consume '}'
					variables.push(var_name);
					break;
				} else {
					var_name.push(c);
					chars.next();
				}
			}
		}
	}

	variables
}

#[instrument(skip(poll_config))]
async fn parse_poll_text_async(text: &str, poll_config: &TwitterPollConfig) -> Result<(String, Vec<String>)> {
	// First, extract variable names needed
	let variable_names = extract_variable_names(text);
	info!(?variable_names);

	// Resolve only the variables we need
	let provider = VariableProvider { config: poll_config.clone() };
	let mut variables = HashMap::new();

	for var_name in variable_names {
		let value = provider.resolve(&var_name).await?;
		variables.insert(var_name, value);
	}

	// Now parse the poll text
	let result = parse_poll_text(text, &variables)?;
	Ok(result)
}

fn parse_poll_text(text: &str, variables: &HashMap<String, String>) -> Result<(String, Vec<String>)> {
	let mut tweet_lines = Vec::new();
	let mut poll_options = Vec::new();

	for line in text.lines() {
		let trimmed = line.trim();
		if let Some(option_text) = trimmed.strip_prefix("- [ ] ") {
			// This is a poll option
			poll_options.push(option_text.to_string());
		} else {
			// This is part of the tweet text (including empty lines)
			tweet_lines.push(line);
		}
	}

	// Join tweet lines and perform variable substitution
	let mut tweet_text = tweet_lines.join("\n");

	// Trim trailing/leading whitespace from the entire tweet text
	tweet_text = tweet_text.trim().to_string();

	// Substitute variables
	for (key, value) in variables {
		let placeholder = format!("${{{key}}}");
		tweet_text = tweet_text.replace(&placeholder, value);
	}

	if poll_options.is_empty() {
		bail!("No poll options found in text. Use '- [ ] option' format");
	}

	if poll_options.len() > 4 {
		bail!("Twitter polls support maximum 4 options, found {}", poll_options.len());
	}

	Ok((tweet_text, poll_options))
}

fn percent_encode(s: &str) -> String {
	s.chars()
		.map(|c| match c {
			'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' => c.to_string(),
			_ => format!("%{:02X}", c as u8),
		})
		.collect()
}

#[derive(Debug, Serialize)]
struct CreateTweetRequest {
	text: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	poll: Option<PollOptions>,
}

#[derive(Debug, Serialize)]
struct PollOptions {
	duration_minutes: u32,
	options: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CreateTweetResponse {
	data: TweetData,
}

#[derive(Debug, Deserialize)]
struct TweetData {
	id: String,
	text: String,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn depleted_credits_skip_the_slot_instead_of_retrying() {
		let class = |code| match status_error(code, String::new()) {
			ScheduleError::Depleted(_) => "depleted",
			ScheduleError::Auth(_) => "auth",
			ScheduleError::Unhandled(_) => "unhandled",
		};
		assert_eq!([402, 401, 403, 500].map(class), ["depleted", "auth", "auth", "unhandled"]);
	}

	#[test]
	fn test_serialize_tweet_request() {
		let request = CreateTweetRequest {
			text: "hello world".to_string(),
			poll: None,
		};
		let json = serde_json::to_string(&request).unwrap();
		insta::assert_snapshot!(json, @r#"{"text":"hello world"}"#);
	}

	#[test]
	fn test_serialize_tweet_with_poll() {
		let request = CreateTweetRequest {
			text: "rust go brrr?".to_string(),
			poll: Some(PollOptions {
				duration_minutes: 1440,
				options: vec!["yes".to_string(), "yes".to_string()],
			}),
		};
		let json = serde_json::to_string(&request).unwrap();
		insta::assert_snapshot!(json, @r#"{"text":"rust go brrr?","poll":{"duration_minutes":1440,"options":["yes","yes"]}}"#);
	}

	#[test]
	fn test_percent_encode() {
		assert_eq!(percent_encode("hello world"), "hello%20world");
		assert_eq!(percent_encode("Hello-World_123"), "Hello-World_123");
		assert_eq!(percent_encode("test@example.com"), "test%40example.com");
		assert_eq!(percent_encode("~test"), "~test");
	}

	#[test]
	fn test_percent_encode_oauth_signature() {
		// Test case from OAuth spec examples
		let signature = "tnnArxj06cWHq44gCs1OSKk/jLY=";
		let encoded = percent_encode(signature);
		assert_eq!(encoded, "tnnArxj06cWHq44gCs1OSKk%2FjLY%3D");
	}

	#[test]
	fn test_extract_variable_names() {
		let text = "Price: ${btc_price}, Date: ${date}";
		let vars = extract_variable_names(text);
		assert_eq!(vars, vec!["btc_price", "date"]);
	}

	#[test]
	fn test_extract_variable_names_empty() {
		let text = "No variables here";
		let vars = extract_variable_names(text);
		assert!(vars.is_empty());
	}

	#[test]
	fn test_parse_poll_text_basic() {
		let text = r#"btc up or down?
- [ ] up
- [ ] down"#;
		let variables = HashMap::new();
		let (tweet_text, options) = parse_poll_text(text, &variables).unwrap();
		assert_eq!(tweet_text, "btc up or down?");
		assert_eq!(options, vec!["up", "down"]);
	}

	#[test]
	fn test_parse_poll_text_with_variable() {
		let text = r#"btc up or down?

for ref, current price: ${btc_price}
- [ ] up
- [ ] down
- [ ] crab
- [ ] see results"#;
		let mut variables = HashMap::new();
		variables.insert("btc_price".to_string(), "1234".to_string());
		let (tweet_text, options) = parse_poll_text(text, &variables).unwrap();
		assert_eq!(tweet_text, "btc up or down?\n\nfor ref, current price: 1234");
		assert_eq!(options, vec!["up", "down", "crab", "see results"]);
	}

	#[test]
	fn test_parse_poll_text_multiple_variables() {
		let text = r#"${coin} price: ${price}
- [ ] buy
- [ ] sell"#;
		let mut variables = HashMap::new();
		variables.insert("coin".to_string(), "BTC".to_string());
		variables.insert("price".to_string(), "$50000".to_string());
		let (tweet_text, options) = parse_poll_text(text, &variables).unwrap();
		assert_eq!(tweet_text, "BTC price: $50000");
		assert_eq!(options, vec!["buy", "sell"]);
	}

	#[test]
	fn test_parse_poll_text_no_options() {
		let text = "just text, no options";
		let variables = HashMap::new();
		let result = parse_poll_text(text, &variables);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("No poll options found"));
	}

	#[test]
	fn test_parse_poll_text_too_many_options() {
		let text = r#"pick one
- [ ] option1
- [ ] option2
- [ ] option3
- [ ] option4
- [ ] option5"#;
		let variables = HashMap::new();
		let result = parse_poll_text(text, &variables);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("maximum 4 options"));
	}

	fn dummy_poll_config() -> TwitterPollConfig {
		use v_utils::Timeframe;
		// Create a timeframe of 1 hour for testing
		let schedule_every: Timeframe = serde_json::from_str("\"1h\"").unwrap();
		TwitterPollConfig {
			text: String::new(),
			duration_hours: 24,
			schedule_every,
			num_of_retries: 3,
		}
	}

	#[tokio::test]
	async fn test_parse_poll_text_async_with_date() {
		let text = r#"Today: ${date}
- [ ] yes
- [ ] no"#;
		let config = dummy_poll_config();
		let (tweet_text, options) = parse_poll_text_async(text, &config).await.unwrap();
		assert!(tweet_text.starts_with("Today: "));
		assert!(tweet_text.contains("UTC"));
		assert_eq!(options, vec!["yes", "no"]);
	}

	#[tokio::test]
	async fn test_parse_poll_text_async_no_variables() {
		let text = r#"Simple poll
- [ ] option1
- [ ] option2"#;
		let config = dummy_poll_config();
		let (tweet_text, options) = parse_poll_text_async(text, &config).await.unwrap();
		assert_eq!(tweet_text, "Simple poll");
		assert_eq!(options, vec!["option1", "option2"]);
	}
}
