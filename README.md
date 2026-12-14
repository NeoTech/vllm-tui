# vllm-tui

A live terminal dashboard and a scriptable CLI for a vLLM server's Prometheus `/metrics` endpoint.
It shows generation and per-request speed, prefill, MTP (speculative decoding) acceptance, latency,
KV cache usage and prefix-cache hits.

It runs on Linux and Windows as a single binary with no runtime dependencies (on macOS, build it
from source with `cargo build --release`).

## Design: a command core with a TUI on top

```
src/engine/      the core: no terminal code
  prom.rs        Prometheus text parser
  metrics.rs     counters → differences between scrapes → derived stats
  session.rs     Command enum + Session::execute(); the text command language
  format.rs      plain-text rendering for the CLI
src/main.rs      CLI: each subcommand runs one or more Commands
src/tui.rs       dashboard: every key and every `:` line becomes a Command
```

Everything the program can do is a `Command` executed by a `Session`. The CLI, `exec` and the TUI
all go through `Session::execute`. The TUI only decides *when* to send `Tick` and how to draw.

## How the numbers are computed

`/metrics` holds counters since the server started. The tool polls at an interval, takes the
difference between two scrapes and divides it by the measured time between them, so a late poll
doesn't skew rates. When a counter goes down, the server has restarted and the rates start over.

| Shown as | Calculation |
|---|---|
| Generation tok/s | Δ`generation_tokens_total` / Δt (all requests together) |
| Per request tok/s | (Δgenerated − Δfirst tokens) / Δ`inter_token_latency_seconds_sum` |
| Prefill (computed) | (Δprompt tokens − Δprefix-cache hits) / Δt |
| MTP tokens/step | 1 + Δaccepted / Δdrafts |
| Draft *n* accepted | Δaccepted at position *n* / Δdrafts |
| Latency p50 / p90 | interpolated from the change in histogram buckets |

"Window" values are smoothed over the last `--window` polls. "Life" values are since server start.

## Usage

```
vllm-tui                         # dashboard on localhost:18300
vllm-tui -u gx10:18300           # another host (port, host:port or a full URL)
vllm-tui snapshot [--json]       # lifetime stats
vllm-tui rates 30s [--json]      # measure over 30 s
vllm-tui -i 2s watch [-c 10] [--json]   # one line (or JSON object) per poll
vllm-tui exec "interval 2" tick tick    # run the command language directly
```

Dashboard keys: `q` quit · `p`/space pause · `r` reset · `+`/`-` interval · `:` command · `?` help.

Commands for `:` and `exec`: `tick`, `snapshot`, `rates [secs]`, `interval <secs>`, `window <n>`,
`url <url|port>`, `pause`, `resume`, `reset`, `help`, `quit`.

Plain HTTP only. For a remote server that isn't exposed on the network, use an SSH tunnel:
`ssh -L 18300:localhost:18300 gx10`, then run `vllm-tui`.

## Building

```
cargo build --release            # target/release/vllm-tui(.exe)
cargo test
```

Rust 1.88 or newer. `.github/workflows/release.yml` builds static Linux binaries (x86_64, aarch64, armv7),
and Windows x86_64 (no macOS). Pushing a `v*` tag publishes them as a GitHub release.
