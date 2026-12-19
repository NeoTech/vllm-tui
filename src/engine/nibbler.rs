//! Nibbler (https://github.com/HelgeMagnusKeck/Nibbler) support. Nibbler serves no Prometheus text: its `/metrics`
//! is a JSON object with running totals over *finished* requests and the 12 newest of them. Live progress is in
//! `/slots`, the model in `/props`, the agent view in `/api/agents`. This module turns those into the same
//! `Counters` and `Gauges` the vLLM path produces, plus a `NibblerView` with what Nibbler's web dashboard shows.

use crate::engine::metrics::{Counters, Gauges, Histogram};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Finished requests kept for display, like the web dashboard.
pub const FINISHED_CAP: usize = 50;
/// Request ids remembered so each finished request is counted once.
const SEEN_CAP: usize = 512;

#[derive(Debug, Clone, Deserialize)]
pub struct Metrics {
    #[serde(default)]
    pub requests: Vec<Finished>,
    pub totals: Totals,
    #[serde(default)]
    pub engine: Option<EngineInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Totals {
    #[serde(default)]
    pub since: f64,
    #[serde(default)]
    pub requests: f64,
    #[serde(default)]
    pub prompt: f64,
    #[serde(default)]
    pub reused: f64,
    #[serde(default)]
    pub written: f64,
    #[serde(default)]
    pub prompt_ms: f64,
    #[serde(default)]
    pub decode_ms: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EngineInfo {
    #[serde(default)]
    pub slots: Option<u32>,
    #[serde(default)]
    pub queued: Option<u32>,
}

/// One line of `/metrics` `requests`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Finished {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub path: String,
    pub slot: Option<i64>,
    /// Start, seconds since 1970.
    #[serde(default)]
    pub time: f64,
    #[serde(default)]
    pub duration_s: f64,
    #[serde(default)]
    pub finish: String,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub reused: u64,
    #[serde(default)]
    pub output_tokens: u64,
    pub prompt_ms: Option<f64>,
    pub decode_tok_s: Option<f64>,
    pub ttft_s: Option<f64>,
    #[serde(default)]
    pub drafts_offered: u64,
    #[serde(default)]
    pub drafts_accepted: u64,
}

/// One row of `/slots`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Slot {
    pub id: i64,
    #[serde(default)]
    pub n_ctx: u64,
    #[serde(default)]
    pub is_processing: bool,
    /// idle, prefill or decoding.
    #[serde(default)]
    pub state: String,
    pub api: Option<String>,
    #[serde(default)]
    pub tok_s: f64,
    #[serde(default)]
    pub generated: u64,
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub prefill_done: u64,
    pub reused: Option<u64>,
    pub ttft_s: Option<f64>,
    /// Tokens written per decode round.
    pub draft_len: Option<f64>,
    #[serde(default)]
    pub ctx_used: u64,
    pub drafts_offered: Option<u64>,
    pub drafts_accepted: Option<u64>,
    pub started: Option<f64>,
    pub read_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Props {
    pub model_alias: Option<String>,
    pub build_info: Option<String>,
    pub nibbler: Option<PropsNibbler>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PropsNibbler {
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentList {
    #[serde(default)]
    pub agents: Vec<Agent>,
}

/// One row of `/api/agents`: a conversation, built from the server's request monitor.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Agent {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub title: String,
    /// waiting, reading, thinking, writing, calling, tool, done, error.
    #[serde(default)]
    pub state: String,
    /// main, subagent, title, summary.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub tools: u64,
    #[serde(default)]
    pub ctx_tokens: u64,
    #[serde(default)]
    pub slot: i64,
    #[serde(default)]
    pub last_at: f64,
    #[serde(default)]
    pub active: bool,
}

/// What the dashboard shows beyond the shared stats.
#[derive(Debug, Clone, Default, Serialize)]
pub struct NibblerView {
    pub version: Option<String>,
    pub build_info: Option<String>,
    /// Counting began (the server's start), seconds since 1970.
    pub since: f64,
    pub n_ctx: Option<u64>,
    pub total_slots: usize,
    pub queued: Option<u32>,
    pub slots: Vec<Slot>,
    /// Newest first, kept across polls up to `FINISHED_CAP`.
    pub finished: Vec<Finished>,
    /// `None` when `/api/agents` could not be read.
    pub agents: Option<Vec<Agent>>,
}

impl NibblerView {
    pub fn agents_working(&self) -> Option<usize> {
        self.agents.as_ref().map(|a| a.iter().filter(|a| a.active).count())
    }
}

/// State kept between polls: Nibbler's totals carry no draft or first-token counts, so they are summed here
/// over the finished requests seen in `/metrics` (each counted once, by id).
#[derive(Debug, Default)]
pub struct Tracker {
    since: Option<f64>,
    seen: VecDeque<String>,
    finished: VecDeque<Finished>,
    drafts_offered: f64,
    drafts_accepted: f64,
    ttft_sum: f64,
    ttft_count: f64,
    pub props: Option<Props>,
}

impl Tracker {
    fn observe(&mut self, m: &Metrics) {
        if self.since.is_some_and(|s| s != m.totals.since) {
            // Restarted: what was summed belongs to the old run. /props was read for the new one already.
            let props = self.props.take();
            *self = Tracker { props, ..Tracker::default() };
        }
        self.since = Some(m.totals.since);
        // Oldest first, so `finished` ends up newest first.
        for r in m.requests.iter().rev() {
            if r.id.is_empty() || self.seen.contains(&r.id) {
                continue;
            }
            self.seen.push_back(r.id.clone());
            if self.seen.len() > SEEN_CAP {
                self.seen.pop_front();
            }
            self.drafts_offered += r.drafts_offered as f64;
            self.drafts_accepted += r.drafts_accepted as f64;
            if let Some(t) = r.ttft_s {
                self.ttft_sum += t;
                self.ttft_count += 1.0;
            }
            self.finished.push_front(r.clone());
            self.finished.truncate(FINISHED_CAP);
        }
    }

    /// Builds counters, gauges and the view from one `/metrics` and the `/slots` read right after it.
    pub fn update(
        &mut self,
        m: &Metrics,
        slots: Vec<Slot>,
        agents: Option<Vec<Agent>>,
    ) -> (Counters, Gauges, NibblerView) {
        self.observe(m);
        let t = &m.totals;
        let busy = || slots.iter().filter(|s| s.is_processing);
        let sum = |f: fn(&Slot) -> f64| busy().map(f).sum::<f64>();

        // Running requests are added to the finished totals, as llmtop and the web dashboard do, so the rates
        // move while a long request runs instead of jumping when it ends.
        let prompt = t.prompt + sum(|s| s.prefill_done as f64);
        let counters = Counters {
            epoch: Some(t.since),
            generated: t.written + sum(|s| s.generated as f64),
            prompt,
            prefix_queries: prompt,
            prefix_hits: t.reused + sum(|s| s.reused.unwrap_or(0) as f64),
            read_seconds: (t.prompt_ms + sum(|s| s.read_ms.unwrap_or(0.0))) / 1000.0,
            // Nibbler's own decode speed: written tokens over decoding time, finished requests only.
            decode_tokens: t.written,
            decode_seconds: t.decode_ms / 1000.0,
            ttft: Histogram { sum: self.ttft_sum, count: self.ttft_count, buckets: Vec::new() },
            draft_tokens: self.drafts_offered + sum(|s| s.drafts_offered.unwrap_or(0) as f64),
            accepted: self.drafts_accepted + sum(|s| s.drafts_accepted.unwrap_or(0) as f64),
            finished: t.requests,
            ..Counters::default()
        };

        let decoding: Vec<f64> = busy().filter(|s| s.state == "decoding").map(|s| s.tok_s).collect();
        let n_ctx = slots.first().map(|s| s.n_ctx).filter(|&n| n > 0);
        let ctx_used: u64 = busy().map(|s| s.ctx_used).sum();
        let total_slots = m
            .engine
            .as_ref()
            .and_then(|e| e.slots)
            .map_or(slots.len(), |n| n as usize);
        let queued = m.engine.as_ref().and_then(|e| e.queued);
        let gauges = Gauges {
            running: busy().count() as f64,
            waiting: queued.unwrap_or(0) as f64,
            kv_usage: n_ctx
                .filter(|_| total_slots > 0)
                .map(|n| ctx_used as f64 / (n as f64 * total_slots as f64)),
            decode_tps: (!decoding.is_empty())
                .then(|| decoding.iter().sum::<f64>() / decoding.len() as f64),
        };

        let props = self.props.as_ref();
        let view = NibblerView {
            version: props.and_then(|p| p.nibbler.as_ref()).and_then(|n| n.version.clone()),
            build_info: props.and_then(|p| p.build_info.clone()),
            since: t.since,
            n_ctx,
            total_slots,
            queued,
            slots,
            finished: self.finished.iter().cloned().collect(),
            agents,
        };
        (counters, gauges, view)
    }

    /// The run the counts belong to (Nibbler's `totals.since`).
    pub fn since(&self) -> Option<f64> {
        self.since
    }

    pub fn model(&self) -> Option<String> {
        self.props.as_ref().and_then(|p| p.model_alias.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::metrics::Stats;

    const METRICS: &str = r#"{"requests": [
      {"id": "r_2", "path": "/v1/chat/completions", "slot": 0, "time": 100.5, "duration_s": 0.2, "finish": "length",
       "prompt_tokens": 26, "reused": 0, "output_tokens": 4, "prompt_ms": 93.8, "decode_tok_s": 69.2, "hit_rate": null,
       "pcie_share": null, "ssd_share": null, "drafts_offered": 6, "drafts_accepted": 3, "ttft_s": 0.15, "draft_len": 1.33},
      {"id": "r_1", "path": "/v1/messages", "slot": null, "time": 99.0, "duration_s": 1.0, "finish": "stop",
       "prompt_tokens": 100, "reused": 50, "output_tokens": 10, "prompt_ms": 10, "decode_tok_s": 50, "hit_rate": null,
       "pcie_share": null, "ssd_share": null, "drafts_offered": 4, "drafts_accepted": 1, "ttft_s": null, "draft_len": 0}
     ],
     "totals": {"since": 1796672730, "requests": 2, "prompt": 126, "reused": 50, "written": 14, "prompt_ms": 103.8,
       "decode_ms": 200, "cost_input_per_million": 0, "cost_output_per_million": 0, "cost_cache_write_per_million": 0,
       "cost_cache_hit_per_million": 0, "cost_usd": 0.0},
     "engine": {"eos_ids": [248046, 248044], "slots": 2, "queued": 1, "rounds": 7, "text_prompt": 0, "vision": {}}}"#;

    const SLOTS: &str = r#"[
      {"id": 0, "n_ctx": 1000, "is_processing": true, "state": "decoding", "api": "chat", "model": "m", "tok_s": 80.0,
       "generated": 6, "max_tokens": 100, "prompt_tokens": 40, "prefill_done": 40, "reused": 10, "ttft_s": 0.1,
       "draft_len": 2.5, "ctx_used": 46, "drafts_offered": 10, "drafts_accepted": 6, "started": 101.0,
       "path": "/v1/chat/completions", "prompt_ms": 5.0, "read_ms": 6.2, "accept_pos": null, "accept_hist": null, "hit": null},
      {"id": 1, "n_ctx": 1000, "is_processing": false, "state": "idle", "api": null, "model": null, "tok_s": 0,
       "generated": 0, "max_tokens": null, "prompt_tokens": 0, "prefill_done": 0, "reused": null, "ttft_s": null,
       "draft_len": null, "ctx_used": 0, "drafts_offered": null, "drafts_accepted": null, "started": null,
       "path": null, "prompt_ms": null, "read_ms": null, "accept_pos": null, "accept_hist": null, "hit": null}
    ]"#;

    #[test]
    fn maps_metrics_and_slots() {
        let m: Metrics = serde_json::from_str(METRICS).unwrap();
        let slots: Vec<Slot> = serde_json::from_str(SLOTS).unwrap();
        let mut t = Tracker::default();
        let (c, g, v) = t.update(&m, slots, None);
        assert_eq!(c.generated, 20.0);
        assert_eq!(c.prompt, 166.0);
        assert_eq!(c.prefix_hits, 60.0);
        assert_eq!(c.draft_tokens, 20.0);
        assert_eq!(c.accepted, 10.0);
        assert_eq!(c.ttft.count, 1.0);
        assert_eq!(g.running, 1.0);
        assert_eq!(g.waiting, 1.0);
        assert_eq!(g.kv_usage, Some(46.0 / 2000.0));
        assert_eq!(g.decode_tps, Some(80.0));
        assert_eq!(v.finished.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), ["r_2", "r_1"]);

        let st = Stats::compute(&c, None);
        assert_eq!(st.spec_accept_rate, Some(0.5));
        assert_eq!(st.per_request_tps, Some(70.0));
        assert_eq!(st.finished_requests, 2.0);

        // Seen requests are not counted twice.
        let (c2, _, v2) = t.update(&m, Vec::new(), None);
        assert_eq!(c2.draft_tokens, 10.0);
        assert_eq!(v2.finished.len(), 2);
    }

    #[test]
    fn restart_changes_epoch() {
        let m: Metrics = serde_json::from_str(METRICS).unwrap();
        let mut t = Tracker::default();
        let (a, _, _) = t.update(&m, Vec::new(), None);
        let mut m2 = m.clone();
        m2.totals.since += 60.0;
        let (b, _, _) = t.update(&m2, Vec::new(), None);
        assert!(b.delta(&a).is_none());
    }
}
