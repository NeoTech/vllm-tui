//! The command core. Every action, from the CLI or the TUI, is a `Command` run by a `Session`.

use crate::engine::metrics::{self, Counters, Gauges, Stats};
use crate::engine::prom::{self, Sample};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use std::collections::VecDeque;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HISTORY_CAP: usize = 1000;
const MIN_INTERVAL: Duration = Duration::from_millis(200);

pub const HELP: &str = "\
Commands (type after ':' in the TUI; the CLI subcommands run the same ones):
  tick | refresh        scrape now and update rates
  snapshot              lifetime stats since the server started
  rates [secs]          scrape twice, N seconds apart (CLI; blocks)
  interval <secs>       polling interval, e.g. 2, 500ms, 1.5s
  window <n>            smooth rates over the last n polls
  url <url|port>        switch endpoint, e.g. 18300 or http://gx10:18300
  pause | resume        stop or restart polling
  reset                 forget history and start fresh
  help | ?              this text
  quit | q              exit

Keys in the TUI: q quit · p/space pause · r reset · +/- interval · : command · ? help";

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Tick,
    Snapshot,
    Rates { over: Duration },
    Interval(Duration),
    Window(usize),
    Url(String),
    Pause,
    Resume,
    TogglePause,
    Reset,
    Help,
    Quit,
}

impl Command {
    /// Parses the text command language shared by the TUI command line and `exec`.
    pub fn parse(input: &str) -> Result<Command> {
        let mut words = input.split_whitespace();
        let Some(head) = words.next() else {
            bail!("empty command");
        };
        let arg = words.next();
        let need = |what: &str| arg.ok_or_else(|| anyhow!("`{head}` needs {what}"));
        let cmd = match head.to_ascii_lowercase().as_str() {
            "tick" | "refresh" => Command::Tick,
            "snapshot" | "snap" => Command::Snapshot,
            "rates" => Command::Rates {
                over: arg.map(parse_duration).transpose()?.unwrap_or(Duration::from_secs(5)),
            },
            "interval" | "i" => Command::Interval(parse_duration(need("a duration")?)?),
            "window" | "w" => Command::Window(
                need("a number")?
                    .parse()
                    .context("window must be a whole number")?,
            ),
            "url" => Command::Url(need("a url or port")?.to_string()),
            "pause" => Command::Pause,
            "resume" => Command::Resume,
            "reset" => Command::Reset,
            "help" | "?" => Command::Help,
            "quit" | "q" | "exit" => Command::Quit,
            other => bail!("unknown command `{other}` (try `help`)"),
        };
        let takes_arg = matches!(
            cmd,
            Command::Rates { .. } | Command::Interval(_) | Command::Window(_) | Command::Url(_)
        );
        if words.next().is_some() || (arg.is_some() && !takes_arg) {
            bail!("too many arguments for `{head}`");
        }
        Ok(cmd)
    }
}

/// Accepts `2`, `2s`, `1.5s`, `500ms`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let (num, scale) = if let Some(n) = s.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else {
        (s, 1.0)
    };
    let v: f64 = num.parse().with_context(|| format!("bad duration `{s}`"))?;
    if !(v.is_finite() && v > 0.0) {
        bail!("duration must be positive");
    }
    Ok(Duration::from_secs_f64(v * scale))
}

/// `18300` → `http://localhost:18300/metrics`, `gx10:18300` → `http://gx10:18300/metrics`.
pub fn normalize_url(input: &str) -> String {
    let s = input.trim();
    let mut url = if s.parse::<u16>().is_ok() {
        format!("http://localhost:{s}")
    } else if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    url = url.trim_end_matches('/').to_string();
    if !url.ends_with("/metrics") {
        url.push_str("/metrics");
    }
    url
}

#[derive(Debug, Clone)]
pub struct Config {
    pub url: String,
    pub interval: Duration,
    pub window: usize,
}

/// Everything known after a command that scraped the server.
#[derive(Debug, Clone, Serialize)]
pub struct Reading {
    pub url: String,
    pub model: Option<String>,
    pub unix_ms: u64,
    pub gauges: Gauges,
    /// Since the server started (no rates: the start time is unknown).
    pub lifetime: Stats,
    /// Since the previous poll.
    pub latest: Option<Stats>,
    /// Over the last `window_polls` polls.
    pub window: Option<Stats>,
    pub window_polls: usize,
    /// A counter went backwards: the server restarted, rates start over.
    pub restarted: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HistoryPoint {
    pub gen_tps: f64,
    pub prefill_tps: f64,
    pub per_request_tps: f64,
}

#[derive(Debug)]
pub enum Output {
    Reading(Box<Reading>),
    Message(String),
    Help(&'static str),
    Quit,
}

pub struct Session {
    cfg: Config,
    agent: ureq::Agent,
    prev: Option<(Instant, Counters)>,
    deltas: VecDeque<(f64, Counters)>,
    history: VecDeque<HistoryPoint>,
    last: Option<Reading>,
    last_error: Option<String>,
    paused: bool,
}

impl Session {
    pub fn new(mut cfg: Config) -> Session {
        cfg.url = normalize_url(&cfg.url);
        cfg.interval = cfg.interval.max(MIN_INTERVAL);
        cfg.window = cfg.window.max(1);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        Session {
            cfg,
            agent,
            prev: None,
            deltas: VecDeque::new(),
            history: VecDeque::new(),
            last: None,
            last_error: None,
            paused: false,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }
    pub fn last(&self) -> Option<&Reading> {
        self.last.as_ref()
    }
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
    pub fn history(&self) -> &VecDeque<HistoryPoint> {
        &self.history
    }
    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn execute(&mut self, cmd: Command) -> Result<Output> {
        match cmd {
            Command::Tick => {
                let result = self.tick();
                self.last_error = result.as_ref().err().map(|e| format!("{e:#}"));
                Ok(Output::Reading(Box::new(result?)))
            }
            Command::Snapshot => {
                let (_, samples) = self.fetch()?;
                Ok(Output::Reading(Box::new(self.reading(&samples, None, None, false))))
            }
            Command::Rates { over } => {
                let (t0, s0) = self.fetch()?;
                thread::sleep(over);
                let (t1, s1) = self.fetch()?;
                let dt = t1.duration_since(t0).as_secs_f64();
                let delta = Counters::from_samples(&s1)
                    .delta(&Counters::from_samples(&s0))
                    .ok_or_else(|| anyhow!("server restarted during the measurement"))?;
                let stats = Stats::compute(&delta, Some(dt));
                Ok(Output::Reading(Box::new(self.reading(&s1, Some(stats), None, false))))
            }
            Command::Interval(d) => {
                self.cfg.interval = d.max(MIN_INTERVAL);
                Ok(Output::Message(format!(
                    "interval set to {:.2}s",
                    self.cfg.interval.as_secs_f64()
                )))
            }
            Command::Window(n) => {
                self.cfg.window = n.max(1);
                while self.deltas.len() > self.cfg.window {
                    self.deltas.pop_front();
                }
                Ok(Output::Message(format!("smoothing over {} polls", self.cfg.window)))
            }
            Command::Url(u) => {
                self.cfg.url = normalize_url(&u);
                self.clear();
                Ok(Output::Message(format!("now polling {}", self.cfg.url)))
            }
            Command::Pause => {
                self.paused = true;
                Ok(Output::Message("paused".into()))
            }
            Command::Resume => {
                self.paused = false;
                // Rates across the pause would hide what happened in it; start a fresh span.
                self.prev = None;
                Ok(Output::Message("resumed".into()))
            }
            Command::TogglePause => {
                let next = if self.paused { Command::Resume } else { Command::Pause };
                self.execute(next)
            }
            Command::Reset => {
                self.clear();
                Ok(Output::Message("history cleared".into()))
            }
            Command::Help => Ok(Output::Help(HELP)),
            Command::Quit => Ok(Output::Quit),
        }
    }

    fn clear(&mut self) {
        self.prev = None;
        self.deltas.clear();
        self.history.clear();
        self.last = None;
        self.last_error = None;
    }

    fn fetch(&self) -> Result<(Instant, Vec<Sample>)> {
        let body = self
            .agent
            .get(&self.cfg.url)
            .call()
            .with_context(|| format!("GET {}", self.cfg.url))?
            .body_mut()
            .read_to_string()
            .context("reading /metrics body")?;
        let at = Instant::now();
        let samples = prom::parse(&body);
        if !samples.iter().any(|s| s.name.starts_with("vllm:")) {
            bail!("{} has no vllm: metrics", self.cfg.url);
        }
        Ok((at, samples))
    }

    fn tick(&mut self) -> Result<Reading> {
        let (at, samples) = self.fetch()?;
        let counters = Counters::from_samples(&samples);
        let mut latest = None;
        let mut restarted = false;
        if let Some((prev_at, prev)) = &self.prev {
            let dt = at.duration_since(*prev_at).as_secs_f64();
            match counters.delta(prev) {
                Some(d) if dt > 0.0 => {
                    let stats = Stats::compute(&d, Some(dt));
                    self.history.push_back(HistoryPoint {
                        gen_tps: stats.gen_tps.unwrap_or(0.0),
                        prefill_tps: stats.prefill_tps.unwrap_or(0.0),
                        per_request_tps: stats.per_request_tps.unwrap_or(0.0),
                    });
                    if self.history.len() > HISTORY_CAP {
                        self.history.pop_front();
                    }
                    self.deltas.push_back((dt, d));
                    while self.deltas.len() > self.cfg.window {
                        self.deltas.pop_front();
                    }
                    latest = Some(stats);
                }
                Some(_) => {}
                None => {
                    restarted = true;
                    self.deltas.clear();
                }
            }
        }
        self.prev = Some((at, counters));

        let window = (!self.deltas.is_empty()).then(|| {
            let mut sum = Counters::default();
            let mut secs = 0.0;
            for (dt, d) in &self.deltas {
                sum.add(d);
                secs += dt;
            }
            Stats::compute(&sum, Some(secs))
        });
        let reading = self.reading(&samples, latest, window, restarted);
        self.last = Some(reading.clone());
        Ok(reading)
    }

    fn reading(
        &self,
        samples: &[Sample],
        latest: Option<Stats>,
        window: Option<Stats>,
        restarted: bool,
    ) -> Reading {
        Reading {
            url: self.cfg.url.clone(),
            model: metrics::model_name(samples),
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            gauges: Gauges::from_samples(samples),
            lifetime: Stats::compute(&Counters::from_samples(samples), None),
            latest,
            window_polls: self.deltas.len(),
            window,
            restarted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(Command::parse("tick").unwrap(), Command::Tick);
        assert_eq!(
            Command::parse("interval 500ms").unwrap(),
            Command::Interval(Duration::from_millis(500))
        );
        assert_eq!(
            Command::parse("rates").unwrap(),
            Command::Rates { over: Duration::from_secs(5) }
        );
        assert_eq!(Command::parse("w 10").unwrap(), Command::Window(10));
        assert!(Command::parse("interval").is_err());
        assert!(Command::parse("bogus").is_err());
        assert!(Command::parse("quit now").is_err());
    }

    #[test]
    fn normalizes_urls() {
        assert_eq!(normalize_url("18300"), "http://localhost:18300/metrics");
        assert_eq!(normalize_url("gx10:18300"), "http://gx10:18300/metrics");
        assert_eq!(
            normalize_url("http://gx10:18300/metrics/"),
            "http://gx10:18300/metrics"
        );
    }
}
