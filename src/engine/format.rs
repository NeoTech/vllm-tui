//! Plain-text rendering of core results, used by the CLI.

use crate::engine::metrics::Stats;
use crate::engine::nibbler::{Agent, Finished, NibblerView, Slot};
use crate::engine::session::Reading;
use std::fmt::Write;

pub fn opt(v: Option<f64>, decimals: usize, unit: &str) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{x:.decimals$}{unit}"),
        _ => "-".to_string(),
    }
}

pub fn pct(v: Option<f64>) -> String {
    opt(v.map(|x| x * 100.0), 1, "%")
}

/// `2140` ms → `2.14 s`, `51.2` ms → `51 ms`.
pub fn ms(v: Option<f64>) -> String {
    match v {
        Some(x) if x >= 1000.0 => format!("{:.2} s", x / 1000.0),
        Some(x) if x.is_finite() => format!("{x:.0} ms"),
        _ => "-".to_string(),
    }
}

/// `20780` → `20.8k`, `1_354_706` → `1.35M`.
pub fn count(v: f64) -> String {
    match v {
        v if v >= 1e9 => format!("{:.2}G", v / 1e9),
        v if v >= 1e6 => format!("{:.2}M", v / 1e6),
        v if v >= 1e4 => format!("{:.1}k", v / 1e3),
        v => format!("{v:.0}"),
    }
}

/// `75` s → `1m 15s`, `11000` s → `3h 03m`.
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        s if s >= 86400 => format!("{}d {:02}h", s / 86400, s % 86400 / 3600),
        s if s >= 3600 => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

fn ratio_pct(a: Option<u64>, b: Option<u64>) -> String {
    match (a, b) {
        (Some(a), Some(b)) if b > 0 => format!("{:.0}%", a as f64 * 100.0 / b as f64),
        _ => "-".into(),
    }
}

/// One Nibbler slot: what it is doing and how far it got.
pub fn slot_line(s: &Slot) -> String {
    match s.state.as_str() {
        _ if !s.is_processing => format!("{:>2} idle", s.id),
        "prefill" => format!(
            "{:>2} reading  {} / {} tok{}",
            s.id,
            count(s.prefill_done as f64),
            count(s.prompt_tokens as f64),
            match s.reused {
                Some(r) if r > 0 => format!(" ({} cached)", count(r as f64)),
                _ => String::new(),
            }
        ),
        state => format!(
            "{:>2} {:<8} {} / {} tok  {} t/s  {} tok/round  accepted {}  ctx {}",
            s.id,
            if state == "decoding" { "writing" } else { state },
            count(s.generated as f64),
            s.max_tokens.filter(|&m| m > 0).map_or("-".into(), |m| count(m as f64)),
            opt(Some(s.tok_s), 1, ""),
            opt(s.draft_len, 2, ""),
            ratio_pct(s.drafts_accepted, s.drafts_offered),
            count(s.ctx_used as f64),
        ),
    }
}

/// One finished Nibbler request; `now` is seconds since 1970.
pub fn finished_line(r: &Finished, now: f64) -> String {
    let ended = r.time + r.duration_s;
    format!(
        "{:>7} ago  {:<9} {:>6} → {:<6} {:>6} t/s  ttft {:>7}  acc {:>4}  {}",
        duration(now - ended),
        r.finish,
        count(r.prompt_tokens as f64),
        count(r.output_tokens as f64),
        opt(r.decode_tok_s, 1, ""),
        ms(r.ttft_s.map(|t| t * 1000.0)),
        ratio_pct(Some(r.drafts_accepted), Some(r.drafts_offered)),
        r.path,
    )
}

/// One Nibbler agent (a conversation).
pub fn agent_line(a: &Agent, now: f64) -> String {
    let when = if a.active { "now".to_string() } else { format!("{} ago", duration(now - a.last_at)) };
    format!(
        "{:<8} {:>8}  {}  [{}, {} req, {} tools, ctx {}]",
        a.state,
        when,
        a.title,
        a.kind,
        a.requests,
        a.tools,
        count(a.ctx_tokens as f64),
    )
}

fn now_secs(r: &Reading) -> f64 {
    r.unix_ms as f64 / 1000.0
}

fn nibbler_report(out: &mut String, r: &Reading, n: &NibblerView) {
    let _ = writeln!(
        out,
        "nibbler {} · up {} · {} slots of {} tokens",
        n.version.as_deref().unwrap_or("?"),
        duration(now_secs(r) - n.since),
        n.total_slots,
        n.n_ctx.map_or("-".into(), |c| count(c as f64)),
    );
    let _ = writeln!(out, "\nslots");
    for s in &n.slots {
        let _ = writeln!(out, "  {}", slot_line(s));
    }
    if !n.finished.is_empty() {
        let _ = writeln!(out, "\nfinished requests (newest first)");
        for f in n.finished.iter().take(12) {
            let _ = writeln!(out, "  {}", finished_line(f, now_secs(r)));
        }
    }
    if let Some(agents) = n.agents.as_ref().filter(|a| !a.is_empty()) {
        let _ = writeln!(out, "\nagents");
        for a in agents.iter().take(12) {
            let _ = writeln!(out, "  {}", agent_line(a, now_secs(r)));
        }
    }
}

pub fn per_pos(st: &Stats) -> String {
    if st.spec_accept_per_pos.is_empty() {
        return "-".into();
    }
    st.spec_accept_per_pos
        .iter()
        .map(|p| format!("{:.1}", p * 100.0))
        .collect::<Vec<_>>()
        .join(" / ")
        + " %"
}

fn section(out: &mut String, title: &str, st: &Stats) {
    let _ = writeln!(out, "\n{title}");
    if st.seconds.is_some() {
        let _ = writeln!(
            out,
            "  generation    {:>12}   prefill {} computed, {} incl. cache hits",
            opt(st.gen_tps, 1, " tok/s"),
            opt(st.prefill_tps, 0, " tok/s"),
            opt(st.prompt_tps, 0, " tok/s")
        );
    }
    if st.read_tps.is_some() {
        let _ = writeln!(out, "  reading       {:>12}   while reading", opt(st.read_tps, 0, " tok/s"));
    }
    let _ = writeln!(
        out,
        "  per request   {:>12}   step {} (p50 {}, p90 {})",
        opt(st.per_request_tps, 1, " tok/s"),
        ms(st.step_ms),
        ms(st.step_p50_ms),
        ms(st.step_p90_ms)
    );
    let _ = writeln!(
        out,
        "  first token   {:>12}   p50 {}, p90 {}",
        ms(st.ttft_mean_ms),
        ms(st.ttft_p50_ms),
        ms(st.ttft_p90_ms)
    );
    let _ = writeln!(
        out,
        "  mtp           {:>12}   accepted {} · per position {}",
        opt(st.spec_mean_len, 2, " tok/step"),
        pct(st.spec_accept_rate),
        per_pos(st)
    );
    let _ = writeln!(out, "  prefix cache  {:>12}   hit rate", pct(st.prefix_hit_rate));
    let _ = writeln!(
        out,
        "  totals        {} generated · {} prompt · {} finished · {} preempted",
        count(st.generated_tokens),
        count(st.prompt_tokens),
        count(st.finished_requests),
        count(st.preemptions)
    );
}

pub fn report(r: &Reading) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "model   {}", r.model.as_deref().unwrap_or("?"));
    let _ = writeln!(out, "url     {} ({})", r.url, r.backend.name());
    let _ = writeln!(
        out,
        "now     {} running · {} waiting · {} {}",
        r.gauges.running,
        r.gauges.waiting,
        if r.nibbler.is_some() { "context used" } else { "kv cache" },
        pct(r.gauges.kv_usage)
    );
    if r.restarted {
        let _ = writeln!(out, "note    server restarted since the previous poll");
    }
    if let Some(st) = &r.latest {
        section(&mut out, &format!("last {:.1}s", st.seconds.unwrap_or(0.0)), st);
    }
    if let Some(st) = &r.window
        && r.window_polls > 1
    {
        let title = format!(
            "last {} polls ({:.1}s)",
            r.window_polls,
            st.seconds.unwrap_or(0.0)
        );
        section(&mut out, &title, st);
    }
    section(&mut out, "since server start", &r.lifetime);
    if let Some(n) = &r.nibbler {
        out.push('\n');
        nibbler_report(&mut out, r, n);
    }
    out
}

/// One line per poll, for `watch`.
pub fn line(r: &Reading) -> String {
    let st = r.window.as_ref().or(r.latest.as_ref());
    let get = |f: fn(&Stats) -> Option<f64>| st.and_then(f);
    format!(
        "gen {:>7} | req {:>7} | prefill {:>7} | run {:>2} wait {:>2} | kv {:>6} | mtp {:>4} | ttft {:>8}{}",
        opt(get(|s| s.gen_tps), 1, ""),
        opt(get(|s| s.per_request_tps).or(r.gauges.decode_tps), 1, ""),
        opt(get(|s| s.prefill_tps), 0, ""),
        r.gauges.running,
        r.gauges.waiting,
        pct(r.gauges.kv_usage),
        opt(get(|s| s.spec_mean_len), 2, ""),
        ms(get(|s| s.ttft_mean_ms)),
        if r.restarted { "  (server restarted)" } else { "" },
    )
}
