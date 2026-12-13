use std::env;
use std::io::BufReader;
use std::process::ExitCode;

use serde::Serialize;
use serde_json::{Value, json};
use ureq::http::Response;
use ureq::{Agent, Body};

pub const RUN_KEY_HEADER: &str = "pneuma-run-key";

#[derive(Clone)]
pub struct Client {
    agent: Agent,
    url: String,
    token: String,
}

impl Client {
    pub fn new(address: &str) -> Result<Self, String> {
        let (url, token) = address
            .split_once("/#")
            .filter(|(url, token)| url.starts_with("http://") && !token.is_empty())
            .ok_or("expected PNEUMA_BUS from pneuma serve")?;
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        Ok(Self { agent: config.into(), url: url.into(), token: token.into() })
    }

    pub fn request(
        &self,
        route: &str,
        data: Option<&impl Serialize>,
    ) -> Result<Response<Body>, String> {
        let url = format!("{}/{route}", self.url);
        let auth = format!("Bearer {}", self.token);
        let response = if let Some(data) = data {
            let body = serde_json::to_vec(data).map_err(|e| format!("bus {route}: {e}"))?;
            self.agent
                .post(url)
                .header("Authorization", auth)
                .header("Content-Type", "application/json")
                .send(body)
        } else {
            self.agent.get(url).header("Authorization", auth).call()
        }
        .map_err(|e| format!("bus {route}: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let error = response.into_body().read_to_string().map_err(|e| e.to_string())?;
            return Err(format!("bus {route}: {status} {error}"));
        }
        Ok(response)
    }

    pub fn cancel(&self, id: &str, run: Option<usize>) -> Result<(), String> {
        self.request("cancel", Some(&json!({"id":id,"run":run})))?;
        Ok(())
    }
}

pub fn command(args: &[String]) -> Result<ExitCode, String> {
    let address = env::var("PNEUMA_BUS").map_err(|_| "PNEUMA_BUS is not set")?;
    let client = Client::new(&address)?;
    let current = || env::var("PNEUMA_RUN").map_err(|_| "PNEUMA_RUN is not set");
    let (cmd, rest) = args.split_first().expect("the caller dispatches a bus command");
    let cmd = cmd.as_str();
    debug_assert!(matches!(cmd, "peers" | "cancel" | "send" | "inbox" | "wait"));
    let data = match cmd {
        "peers" if rest.is_empty() => None,
        "cancel" if rest.len() == 1 => {
            client.cancel(&rest[0], None)?;
            return Ok(ExitCode::SUCCESS);
        }
        "send" if rest.len() == 2 => {
            let to = if rest[0] == "parent" {
                env::var("PNEUMA_PARENT").map_err(|_| "no parent run")?
            } else {
                rest[0].clone()
            };
            client.request(cmd, Some(&json!({"from":current()?,"to":to,"text":rest[1]})))?;
            return Ok(ExitCode::SUCCESS);
        }
        "inbox" => {
            let timeout = match rest {
                [] => Some(0.),
                [flag] if flag == "--hook" => Some(0.),
                [flag] if flag == "--wait" => None,
                [flag, seconds] if flag == "--wait" => Some(seconds_value(seconds)?),
                _ => return Err("expected inbox [--wait [SECS]]".into()),
            };
            Some(json!({"id":current()?,"timeout":timeout}))
        }
        "wait" => Some(wait_args(rest)?),
        _ => return Err(format!("invalid {cmd} arguments")),
    };
    let body = client.request(cmd, data.as_ref())?.into_body();
    let items: Vec<Value> =
        serde_json::from_reader(BufReader::new(body.into_reader())).map_err(|e| e.to_string())?;
    if rest == ["--hook"] && cmd == "inbox" {
        if !items.is_empty() {
            let text = Value::Array(items).to_string();
            println!(
                "{}",
                json!({"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":text}})
            );
        }
    } else {
        for item in items {
            println!("{item}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn seconds_value(value: &str) -> Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.)
        .ok_or_else(|| format!("expected non-negative seconds, got {value:?}"))
}

fn wait_args(rest: &[String]) -> Result<Value, String> {
    let mut ids = vec![];
    let mut timeout = None;
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if arg == "--timeout" {
            timeout = Some(seconds_value(args.next().ok_or("--timeout needs seconds")?)?);
        } else {
            ids.push(arg);
        }
    }
    if ids.is_empty() {
        return Err("wait needs at least one id".into());
    }
    debug_assert!(ids.iter().all(|id| id.as_str() != "--timeout"));
    debug_assert!(timeout.is_none_or(|seconds| seconds.is_finite() && seconds >= 0.));
    Ok(json!({"ids":ids,"timeout":timeout}))
}
