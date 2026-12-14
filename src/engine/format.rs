//! Plain-text rendering of core results, used by the CLI.

use crate::engine::metrics::Stats;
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
    let _ = writeln!(out, "url     {}", r.url);
    let _ = writeln!(
        out,
        "now     {} running · {} waiting · kv cache {}",
        r.gauges.running,
        r.gauges.waiting,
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
    out
}

/// One line per poll, for `watch`.
pub fn line(r: &Reading) -> String {
    let st = r.window.as_ref().or(r.latest.as_ref());
    let get = |f: fn(&Stats) -> Option<f64>| st.and_then(f);
    format!(
        "gen {:>7} | req {:>7} | prefill {:>7} | run {:>2} wait {:>2} | kv {:>6} | mtp {:>4} | ttft {:>8}{}",
        opt(get(|s| s.gen_tps), 1, ""),
        opt(get(|s| s.per_request_tps), 1, ""),
        opt(get(|s| s.prefill_tps), 0, ""),
        r.gauges.running,
        r.gauges.waiting,
        pct(r.gauges.kv_usage),
        opt(get(|s| s.spec_mean_len), 2, ""),
        ms(get(|s| s.ttft_mean_ms)),
        if r.restarted { "  (server restarted)" } else { "" },
    )
}
