mod engine;
mod tui;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use engine::format;
use engine::session::{Command, Config, Output, Reading, Session, parse_duration};
use std::time::{Duration, Instant};

/// Live view of a vLLM or Nibbler server's /metrics: throughput, MTP acceptance, latency, KV cache.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Server to poll: a port, host:port, or full URL (`/metrics` is added if missing).
    #[arg(long, short, global = true, default_value = "18300")]
    url: String,

    /// Polling interval (`1`, `500ms`, `2s`).
    #[arg(long, short, global = true, default_value = "1s", value_parser = parse_duration)]
    interval: Duration,

    /// Smooth rates over this many polls.
    #[arg(long, short, global = true, default_value_t = 5)]
    window: usize,

    /// API key, sent as `Authorization: Bearer` (Nibbler started with `--api-key` needs it).
    #[arg(long, global = true, env = "VLLM_TUI_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive dashboard (the default).
    Tui,
    /// Lifetime stats since the server started.
    Snapshot {
        #[arg(long)]
        json: bool,
    },
    /// Measure rates over a span: scrape, wait, scrape again.
    Rates {
        /// How long to measure (`5`, `30s`).
        #[arg(default_value = "5s", value_parser = parse_duration)]
        over: Duration,
        #[arg(long)]
        json: bool,
    },
    /// Print one line (or JSON object) per poll until stopped.
    Watch {
        /// Stop after this many polls.
        #[arg(long, short)]
        count: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Run commands from the TUI command language, e.g. `exec "interval 2" tick tick`.
    Exec {
        #[arg(required = true)]
        commands: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut session = Session::new(Config {
        url: cli.url,
        interval: cli.interval,
        window: cli.window,
        api_key: cli.api_key.filter(|k| !k.is_empty()),
    });
    match cli.command.unwrap_or(Cmd::Tui) {
        Cmd::Tui => tui::run(session),
        Cmd::Snapshot { json } => run_one(&mut session, Command::Snapshot, json).map(drop),
        Cmd::Rates { over, json } => run_one(&mut session, Command::Rates { over }, json).map(drop),
        Cmd::Watch { count, json } => watch(&mut session, count, json),
        Cmd::Exec { commands, json } => {
            // Parse everything first so a typo fails before anything runs.
            let commands = commands
                .iter()
                .map(|t| Command::parse(t))
                .collect::<Result<Vec<_>>>()?;
            let mut last_tick: Option<Instant> = None;
            for cmd in commands {
                if cmd == Command::Tick {
                    // Space ticks by the interval, or the rates would cover ~0 seconds.
                    if let Some(t) = last_tick {
                        let due = t + session.config().interval;
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    last_tick = Some(Instant::now());
                }
                if run_one(&mut session, cmd, json)? {
                    break;
                }
            }
            Ok(())
        }
    }
}

/// Runs one command and prints its output. Returns true when the command asks to quit.
fn run_one(session: &mut Session, cmd: Command, json: bool) -> Result<bool> {
    match session.execute(cmd)? {
        Output::Reading(r) => print_reading(&r, json)?,
        Output::Message(m) if json => println!("{}", serde_json::json!({ "message": m })),
        Output::Message(m) => println!("{m}"),
        Output::Help(h) => println!("{h}"),
        Output::Quit => return Ok(true),
    }
    Ok(false)
}

fn print_reading(r: &Reading, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(r)?);
    } else {
        print!("{}", format::report(r));
    }
    Ok(())
}

fn watch(session: &mut Session, count: Option<u64>, json: bool) -> Result<()> {
    if count == Some(0) {
        bail!("--count must be at least 1");
    }
    let start = Instant::now();
    let mut polls = 0u64;
    loop {
        let due = Instant::now() + session.config().interval;
        match session.execute(Command::Tick) {
            Ok(Output::Reading(r)) if json => println!("{}", serde_json::to_string(&r)?),
            Ok(Output::Reading(r)) if r.latest.is_none() && !r.restarted => {
                eprintln!("watching {} ({})", r.url, r.model.as_deref().unwrap_or("?"))
            }
            Ok(Output::Reading(r)) => {
                println!("{:>7.1}s  {}", start.elapsed().as_secs_f64(), format::line(&r))
            }
            Ok(_) => {}
            Err(e) => eprintln!("{:>7.1}s  error: {e:#}", start.elapsed().as_secs_f64()),
        }
        polls += 1;
        // The first poll only sets the baseline, so `--count n` prints n rate lines.
        if count.is_some_and(|c| polls > c) {
            return Ok(());
        }
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
}
