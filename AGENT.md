# AGENT.md

Guidance for coding agents working in this repository. Read this before changing code.

## What this is

`vllm-tui` is a small Rust tool that polls a vLLM server's Prometheus `/metrics` endpoint (or a
[Nibbler](https://github.com/HelgeMagnusKeck/Nibbler) server's JSON one) and shows
live throughput, MTP (speculative decoding) acceptance, latency, KV cache and prefix-cache stats.
It has a scriptable CLI and a ratatui dashboard. It started as a spike; keep it small and simple.

## Golden rule: command core, UI on top

All behaviour lives in `src/engine/` and is reached through one entry point:

```rust
Session::execute(Command) -> Result<Output>
```

- The CLI (`src/main.rs`) maps subcommands to `Command`s and prints the `Output`.
- The TUI (`src/tui.rs`) maps keys and `:` lines to `Command`s, decides *when* to send `Tick`,
  and draws. It must not compute metrics or talk HTTP itself.
- `src/engine/` must never import ratatui or crossterm.

A new feature normally means: add a `Command` variant (and its text form in `Command::parse` and
`HELP`), handle it in `Session::execute`, then expose it in the CLI and/or TUI.

## Codebase overview

```
Cargo.toml                   deps: ratatui, clap, ureq (no default features = no TLS), serde, anyhow
src/main.rs                  CLI (clap): tui (default), snapshot, rates, watch, exec
src/tui.rs                   dashboard: App state, key handling, layout and widgets
src/engine/mod.rs            module list (named `engine`, not `core`, to avoid clashing with Rust's core crate)
src/engine/prom.rs           Prometheus text-format parser → Vec<Sample{name, labels, value}>
src/engine/nibbler.rs        Nibbler: serde types for /metrics, /slots, /props, /api/agents; Tracker maps them
                             to Counters + Gauges + NibblerView (slots, finished requests, agents)
src/engine/metrics.rs        Counters (from samples), Counters::delta / add, Histogram quantiles,
                             Gauges, Stats::compute (all derived numbers)
src/engine/session.rs        Command enum + parser, Session (polling state, history, window),
                             Reading (what a scrape produced), Output, HELP text, URL normalising
src/engine/format.rs         plain-text rendering of Readings for the CLI + number formatting helpers
.github/workflows/release.yml  build on push/PR; on a `v*` tag publish a GitHub release
```

### Data flow

1. `Session::fetch` GETs `/metrics` (ureq, 5 s timeout) and returns a backend-neutral `Scrape`
   (counters, gauges, model, optional `NibblerView`). A body that starts with `{` is Nibbler:
   `fetch_nibbler` then also GETs `/slots`, `/props` (once per run) and `/api/agents` (optional).
   Otherwise `prom::parse` → `Vec<Sample>`.
2. vLLM: `Counters::from_samples` sums counters across label sets (e.g. all `finished_reason`s) and
   builds histograms (`_sum`, `_count`, `_bucket{le}`).
3. On `Tick`, the difference to the previous scrape (`Counters::delta`) divided by the *measured*
   time between scrapes gives rates. A counter going down means the server restarted:
   the delta is dropped and `Reading.restarted` is set.
4. Deltas are kept for the last `window` polls and summed for smoothed stats.
   `HistoryPoint`s (up to 1000) feed the TUI sparklines.
   `Counters.epoch` (Nibbler's `totals.since`) changing also counts as a restart.
5. `Stats::compute(counters, seconds)` derives every displayed number. With `seconds = None`
   (lifetime since server start) there are no rates, only ratios.

### Metric definitions (keep these in sync with README)

| Stat | Formula |
|---|---|
| `gen_tps` | Δgeneration_tokens / Δt |
| `prompt_tps` | Δprompt_tokens / Δt (includes prefix-cache hits) |
| `prefill_tps` | (Δprompt_tokens − Δprefix_cache_hits) / Δt (actually computed) |
| `per_request_tps` | Δdecode_tokens / Δdecode_seconds (vLLM: generated − ttft_count over the ITL sum) |
| `read_tps` | (Δprompt − Δprefix_hits) / Δread_seconds (Nibbler only) |
| `step_ms` | inter-token latency mean; one step yields several tokens with MTP |
| `spec_mean_len` | 1 + Δaccepted / Δdrafts |
| `spec_accept_per_pos[n]` | Δaccepted at position n / Δdrafts |
| quantiles | linear interpolation inside histogram buckets, like Prometheus |

vLLM metric names are constants at the top of `metrics.rs`. `kv_cache_usage_perc` falls back to
the older `gpu_cache_usage_perc`. Metric names change between vLLM versions; when one goes
missing the stat shows `-` and nothing crashes. Keep it that way.

### Nibbler

Nibbler's totals cover finished requests only, so `Tracker::update` adds the running slots' tokens.
Read `/metrics` before `/slots`: a request that ends in between is then counted in neither
(a dip that the next poll makes up), never in both (that would look like a restart). Draft and
first-token counts are not in the totals. They are summed from the `requests` list (by id, once)
and so cover only the time since vllm-tui started. The README has the full table.

## Conventions

- Rust edition 2024, MSRV 1.88 (`let` chains are used). The gx10 builds with Rust 1.95.
- `anyhow` for errors; add context with `.context(...)` and print errors with `{e:#}`.
- Optional numbers are `Option<f64>`; render them with `format::opt` / `pct` / `ms` / `count`,
  which print `-` for missing values.
- Every engine type that the CLI prints as JSON derives `Serialize`. The `--json` output is a
  public interface: add fields freely, but don't rename or remove them without a reason.
- No TLS on purpose: `ureq` has default features off so the binaries stay small and build
  without a C toolchain on every target. Remote servers are reached through an SSH tunnel.
- The TUI never blocks on long work: `rates` and `snapshot` are refused there (the dashboard
  already shows that data).

## Build, test, run

```
cargo build              # debug
cargo test               # unit tests for the parser, counters/stats, command parsing, URLs
cargo build --release    # LTO + strip, ~1.6 MB on Windows, ~0.7 MB compressed per platform
cargo run -- -u 18300 snapshot
cargo run -- -u gx10:18300 -i 2s watch -c 5
```

There is no mock server. To try changes against real data, tunnel to the gx10
(`ssh -N -L 18399:localhost:18300 gx10`) and use `-u 18399`. To look at the TUI without a
terminal of your own, run it in tmux on the gx10 and use `tmux capture-pane -p`.

Before committing: `cargo test` and `cargo build` with no warnings. If you touch platform code,
also run `cargo check --target aarch64-apple-darwin` and
`cargo check --target x86_64-unknown-linux-gnu`.

## Releases

CI (`.github/workflows/release.yml`) builds on every push and PR for:
Linux x86_64, aarch64, armv7 (static musl), Windows x86_64 (msvc) and macOS arm64.
Pushing a tag `vX.Y.Z` also publishes a GitHub release with the archives and `SHA256SUMS`.
Bump `version` in `Cargo.toml` before tagging. Only tag when the user asks for a release.

## Known limitations / ideas

- HTTP only, one server at a time, single engine (labels like `engine="0"` are summed).
- Nibbler has no tokens/step, per-position acceptance or latency histograms; those show `-`.
- The MTP layer's FP8 experts and other per-model details are out of scope; this tool only reads
  `/metrics`.
