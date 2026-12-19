//! Turns raw samples into vLLM counters, differences between scrapes, and derived stats.

use crate::engine::prom::Sample;
use serde::Serialize;

const GEN: &str = "vllm:generation_tokens_total";
const PROMPT: &str = "vllm:prompt_tokens_total";
const ITL: &str = "vllm:inter_token_latency_seconds";
const TTFT: &str = "vllm:time_to_first_token_seconds";
const DRAFTS: &str = "vllm:spec_decode_num_drafts_total";
const DRAFT_TOKENS: &str = "vllm:spec_decode_num_draft_tokens_total";
const ACCEPTED: &str = "vllm:spec_decode_num_accepted_tokens_total";
const ACCEPTED_POS: &str = "vllm:spec_decode_num_accepted_tokens_per_pos_total";
const PREFIX_QUERIES: &str = "vllm:prefix_cache_queries_total";
const PREFIX_HITS: &str = "vllm:prefix_cache_hits_total";
const PREEMPTIONS: &str = "vllm:num_preemptions_total";
const FINISHED: &str = "vllm:request_success_total";
const RUNNING: &str = "vllm:num_requests_running";
const WAITING: &str = "vllm:num_requests_waiting";
const KV_USAGE: &str = "vllm:kv_cache_usage_perc";
const KV_USAGE_OLD: &str = "vllm:gpu_cache_usage_perc";

fn find<'a>(samples: &'a [Sample], name: &'a str) -> impl Iterator<Item = &'a Sample> + 'a {
    samples.iter().filter(move |s| s.name == name)
}

fn sum_of(samples: &[Sample], name: &str) -> Option<f64> {
    let mut it = find(samples, name).peekable();
    it.peek()?;
    Some(it.map(|s| s.value).sum())
}

fn total(samples: &[Sample], name: &str) -> f64 {
    sum_of(samples, name).unwrap_or(0.0)
}

pub fn model_name(samples: &[Sample]) -> Option<String> {
    samples.iter().find_map(|s| s.labels.get("model_name").cloned())
}

/// A cumulative histogram: `buckets` holds `(upper bound, cumulative count)` sorted by bound.
#[derive(Debug, Clone, Default)]
pub struct Histogram {
    pub sum: f64,
    pub count: f64,
    pub buckets: Vec<(f64, f64)>,
}

impl Histogram {
    fn from_samples(samples: &[Sample], base: &str) -> Histogram {
        let bucket_name = format!("{base}_bucket");
        let mut buckets: Vec<(f64, f64)> = Vec::new();
        for s in find(samples, &bucket_name) {
            let Some(le) = s.labels.get("le").and_then(|v| parse_le(v)) else {
                continue;
            };
            match buckets.iter_mut().find(|(b, _)| *b == le) {
                Some((_, c)) => *c += s.value,
                None => buckets.push((le, s.value)),
            }
        }
        buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
        Histogram {
            sum: total(samples, &format!("{base}_sum")),
            count: total(samples, &format!("{base}_count")),
            buckets,
        }
    }

    fn delta(&self, prev: &Histogram) -> Histogram {
        Histogram {
            sum: (self.sum - prev.sum).max(0.0),
            count: (self.count - prev.count).max(0.0),
            buckets: self
                .buckets
                .iter()
                .map(|&(le, c)| (le, (c - prev.bucket(le)).max(0.0)))
                .collect(),
        }
    }

    fn add(&mut self, other: &Histogram) {
        self.sum += other.sum;
        self.count += other.count;
        for &(le, c) in &other.buckets {
            match self.buckets.iter_mut().find(|(b, _)| *b == le) {
                Some((_, mine)) => *mine += c,
                None => self.buckets.push((le, c)),
            }
        }
        self.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    }

    fn bucket(&self, le: f64) -> f64 {
        self.buckets
            .iter()
            .find(|(b, _)| *b == le)
            .map_or(0.0, |(_, c)| *c)
    }

    pub fn mean(&self) -> Option<f64> {
        ratio(self.sum, self.count)
    }

    /// Estimates a quantile by linear interpolation inside the bucket, like Prometheus does.
    pub fn quantile(&self, q: f64) -> Option<f64> {
        let total = self.buckets.last()?.1;
        if total <= 0.0 {
            return None;
        }
        let target = q * total;
        let (mut prev_le, mut prev_c) = (0.0, 0.0);
        for &(le, c) in &self.buckets {
            if c >= target {
                if le.is_infinite() {
                    return Some(prev_le);
                }
                let span = c - prev_c;
                let frac = if span > 0.0 { (target - prev_c) / span } else { 0.0 };
                return Some(prev_le + (le - prev_le) * frac);
            }
            prev_le = le;
            prev_c = c;
        }
        Some(prev_le)
    }
}

fn parse_le(v: &str) -> Option<f64> {
    match v {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        _ => v.parse().ok(),
    }
}

fn ratio(a: f64, b: f64) -> Option<f64> {
    (b > 0.0).then(|| a / b)
}

/// The monotonically increasing counters, either absolute (since server start) or a difference.
#[derive(Debug, Clone, Default)]
pub struct Counters {
    /// Identifies a server run where the backend says so (Nibbler's `totals.since`); a change means a restart.
    pub epoch: Option<f64>,
    pub generated: f64,
    pub prompt: f64,
    pub itl: Histogram,
    pub ttft: Histogram,
    pub drafts: f64,
    pub draft_tokens: f64,
    pub accepted: f64,
    pub accepted_per_pos: Vec<f64>,
    pub prefix_queries: f64,
    pub prefix_hits: f64,
    pub preemptions: f64,
    pub finished: f64,
    /// Time spent reading (prefilling) prompts, where the backend reports it (Nibbler).
    pub read_seconds: f64,
    /// Tokens produced while decoding and the time that took, for the per-request speed.
    pub decode_tokens: f64,
    pub decode_seconds: f64,
}

impl Counters {
    pub fn from_samples(samples: &[Sample]) -> Counters {
        let mut accepted_per_pos = Vec::new();
        for s in find(samples, ACCEPTED_POS) {
            if let Some(pos) = s.labels.get("position").and_then(|p| p.parse::<usize>().ok()) {
                if accepted_per_pos.len() <= pos {
                    accepted_per_pos.resize(pos + 1, 0.0);
                }
                accepted_per_pos[pos] += s.value;
            }
        }
        let generated = total(samples, GEN);
        let itl = Histogram::from_samples(samples, ITL);
        let ttft = Histogram::from_samples(samples, TTFT);
        Counters {
            epoch: None,
            // The first token of each request comes from prefill, not from a decode step.
            decode_tokens: (generated - ttft.count).max(0.0),
            decode_seconds: itl.sum,
            read_seconds: 0.0,
            generated,
            prompt: total(samples, PROMPT),
            itl,
            ttft,
            drafts: total(samples, DRAFTS),
            draft_tokens: total(samples, DRAFT_TOKENS),
            accepted: total(samples, ACCEPTED),
            accepted_per_pos,
            prefix_queries: total(samples, PREFIX_QUERIES),
            prefix_hits: total(samples, PREFIX_HITS),
            preemptions: total(samples, PREEMPTIONS),
            finished: total(samples, FINISHED),
        }
    }

    /// `self - prev`, or `None` when a counter went backwards (the server restarted).
    pub fn delta(&self, prev: &Counters) -> Option<Counters> {
        let reset = self.epoch != prev.epoch
            || self.generated < prev.generated
            || self.prompt < prev.prompt
            || self.itl.count < prev.itl.count
            || self.finished < prev.finished;
        if reset {
            return None;
        }
        let d = |a: f64, b: f64| (a - b).max(0.0);
        Some(Counters {
            epoch: self.epoch,
            read_seconds: d(self.read_seconds, prev.read_seconds),
            decode_tokens: d(self.decode_tokens, prev.decode_tokens),
            decode_seconds: d(self.decode_seconds, prev.decode_seconds),
            generated: d(self.generated, prev.generated),
            prompt: d(self.prompt, prev.prompt),
            itl: self.itl.delta(&prev.itl),
            ttft: self.ttft.delta(&prev.ttft),
            drafts: d(self.drafts, prev.drafts),
            draft_tokens: d(self.draft_tokens, prev.draft_tokens),
            accepted: d(self.accepted, prev.accepted),
            accepted_per_pos: self
                .accepted_per_pos
                .iter()
                .enumerate()
                .map(|(i, v)| d(*v, prev.accepted_per_pos.get(i).copied().unwrap_or(0.0)))
                .collect(),
            prefix_queries: d(self.prefix_queries, prev.prefix_queries),
            prefix_hits: d(self.prefix_hits, prev.prefix_hits),
            preemptions: d(self.preemptions, prev.preemptions),
            finished: d(self.finished, prev.finished),
        })
    }

    pub fn add(&mut self, o: &Counters) {
        self.generated += o.generated;
        self.prompt += o.prompt;
        self.itl.add(&o.itl);
        self.ttft.add(&o.ttft);
        self.drafts += o.drafts;
        self.draft_tokens += o.draft_tokens;
        self.accepted += o.accepted;
        if self.accepted_per_pos.len() < o.accepted_per_pos.len() {
            self.accepted_per_pos.resize(o.accepted_per_pos.len(), 0.0);
        }
        for (i, v) in o.accepted_per_pos.iter().enumerate() {
            self.accepted_per_pos[i] += v;
        }
        self.prefix_queries += o.prefix_queries;
        self.prefix_hits += o.prefix_hits;
        self.preemptions += o.preemptions;
        self.finished += o.finished;
        self.read_seconds += o.read_seconds;
        self.decode_tokens += o.decode_tokens;
        self.decode_seconds += o.decode_seconds;
    }
}

/// Point-in-time values.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Gauges {
    pub running: f64,
    pub waiting: f64,
    /// Fraction 0..1 of the KV cache in use.
    pub kv_usage: Option<f64>,
    /// Mean decode speed of the requests decoding right now (Nibbler's slots; vLLM has no such gauge).
    pub decode_tps: Option<f64>,
}

impl Gauges {
    pub fn from_samples(samples: &[Sample]) -> Gauges {
        Gauges {
            running: total(samples, RUNNING),
            waiting: total(samples, WAITING),
            kv_usage: sum_of(samples, KV_USAGE).or_else(|| sum_of(samples, KV_USAGE_OLD)),
            decode_tps: None,
        }
    }
}

/// Human-meaningful numbers derived from a set of counters.
/// Rates (`*_tps`) are only present when the counters cover a known time span.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    pub seconds: Option<f64>,
    /// Generated tokens per second, all requests together.
    pub gen_tps: Option<f64>,
    /// Prompt tokens taken in per second, prefix-cache hits included.
    pub prompt_tps: Option<f64>,
    /// Prompt tokens actually computed per second (prompt minus prefix-cache hits).
    pub prefill_tps: Option<f64>,
    /// Prompt tokens computed per second of reading time (Nibbler only: it reports its own reading clock).
    pub read_tps: Option<f64>,
    /// Decode speed one request sees: tokens after the first, divided by time spent decoding.
    pub per_request_tps: Option<f64>,
    /// Mean time per decode step (with speculation, one step yields several tokens).
    pub step_ms: Option<f64>,
    pub step_p50_ms: Option<f64>,
    pub step_p90_ms: Option<f64>,
    pub ttft_mean_ms: Option<f64>,
    pub ttft_p50_ms: Option<f64>,
    pub ttft_p90_ms: Option<f64>,
    /// Tokens produced per speculative step (1 + accepted drafts).
    pub spec_mean_len: Option<f64>,
    pub spec_accept_rate: Option<f64>,
    pub spec_accept_per_pos: Vec<f64>,
    pub prefix_hit_rate: Option<f64>,
    pub generated_tokens: f64,
    pub prompt_tokens: f64,
    pub finished_requests: f64,
    pub preemptions: f64,
}

impl Stats {
    pub fn compute(c: &Counters, seconds: Option<f64>) -> Stats {
        let rate = |v: f64| seconds.and_then(|s| ratio(v, s));
        let ms = |v: Option<f64>| v.map(|x| x * 1000.0);
        Stats {
            seconds,
            gen_tps: rate(c.generated),
            prompt_tps: rate(c.prompt),
            prefill_tps: rate((c.prompt - c.prefix_hits).max(0.0)),
            read_tps: ratio((c.prompt - c.prefix_hits).max(0.0), c.read_seconds),
            per_request_tps: ratio(c.decode_tokens, c.decode_seconds),
            step_ms: ms(c.itl.mean()),
            step_p50_ms: ms(c.itl.quantile(0.5)),
            step_p90_ms: ms(c.itl.quantile(0.9)),
            ttft_mean_ms: ms(c.ttft.mean()),
            ttft_p50_ms: ms(c.ttft.quantile(0.5)),
            ttft_p90_ms: ms(c.ttft.quantile(0.9)),
            spec_mean_len: ratio(c.accepted, c.drafts).map(|r| 1.0 + r),
            spec_accept_rate: ratio(c.accepted, c.draft_tokens),
            spec_accept_per_pos: if c.drafts > 0.0 {
                c.accepted_per_pos.iter().map(|a| a / c.drafts).collect()
            } else {
                Vec::new()
            },
            prefix_hit_rate: ratio(c.prefix_hits, c.prefix_queries),
            generated_tokens: c.generated,
            prompt_tokens: c.prompt,
            finished_requests: c.finished,
            preemptions: c.preemptions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::prom::parse;

    const A: &str = r#"
vllm:generation_tokens_total{engine="0",model_name="m"} 1000
vllm:prompt_tokens_total{engine="0",model_name="m"} 50000
vllm:spec_decode_num_drafts_total{engine="0",model_name="m"} 100
vllm:spec_decode_num_draft_tokens_total{engine="0",model_name="m"} 300
vllm:spec_decode_num_accepted_tokens_total{engine="0",model_name="m"} 180
vllm:spec_decode_num_accepted_tokens_per_pos_total{engine="0",model_name="m",position="0"} 80
vllm:spec_decode_num_accepted_tokens_per_pos_total{engine="0",model_name="m",position="1"} 60
vllm:spec_decode_num_accepted_tokens_per_pos_total{engine="0",model_name="m",position="2"} 40
vllm:inter_token_latency_seconds_sum{engine="0",model_name="m"} 5
vllm:inter_token_latency_seconds_count{engine="0",model_name="m"} 100
vllm:inter_token_latency_seconds_bucket{engine="0",le="0.04",model_name="m"} 20
vllm:inter_token_latency_seconds_bucket{engine="0",le="0.06",model_name="m"} 80
vllm:inter_token_latency_seconds_bucket{engine="0",le="+Inf",model_name="m"} 100
vllm:time_to_first_token_seconds_count{engine="0",model_name="m"} 10
vllm:request_success_total{engine="0",finished_reason="stop",model_name="m"} 9
vllm:request_success_total{engine="0",finished_reason="length",model_name="m"} 1
vllm:num_requests_running{engine="0",model_name="m"} 2
vllm:kv_cache_usage_perc{engine="0",model_name="m"} 0.25
"#;

    #[test]
    fn lifetime_stats() {
        let s = parse(A);
        let c = Counters::from_samples(&s);
        let st = Stats::compute(&c, None);
        assert_eq!(st.gen_tps, None);
        assert_eq!(st.spec_mean_len, Some(2.8));
        assert_eq!(st.spec_accept_rate, Some(0.6));
        assert_eq!(st.spec_accept_per_pos, vec![0.8, 0.6, 0.4]);
        assert_eq!(st.finished_requests, 10.0);
        // (1000 - 10 first tokens) / 5 s decoding
        assert_eq!(st.per_request_tps, Some(198.0));
        // 50% of 100 = 50, inside (0.04, 0.06]: 0.04 + 0.02 * (30/60)
        assert!((st.step_p50_ms.unwrap() - 50.0).abs() < 1e-9);
        let g = Gauges::from_samples(&s);
        assert_eq!(g.running, 2.0);
        assert_eq!(g.kv_usage, Some(0.25));
        assert_eq!(model_name(&s).as_deref(), Some("m"));
    }

    #[test]
    fn delta_and_reset() {
        let a = Counters::from_samples(&parse(A));
        let mut b = a.clone();
        b.generated += 500.0;
        let d = b.delta(&a).unwrap();
        assert_eq!(Stats::compute(&d, Some(5.0)).gen_tps, Some(100.0));
        assert!(a.delta(&b).is_none(), "counter going down means restart");
    }
}
