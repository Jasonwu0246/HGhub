//! 媒体请求测速：内存里记最近 500 次 /media 请求（种类、耗时、大小、是否命中缓存），
//! `GET /api/media-stats` 给出汇总，用来判断卡顿出在上游这一程还是手机这一程。

use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Mutex, time::{SystemTime, UNIX_EPOCH}};

const KEEP: usize = 500;

#[derive(Clone)]
struct Rec {
    at: u64,
    kind: String,
    ms: u64,
    bytes: usize,
    hit: bool,
    ok: bool,
}

pub struct Stats {
    recs: Mutex<VecDeque<Rec>>,
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

impl Stats {
    pub fn new() -> Self {
        Self { recs: Mutex::new(VecDeque::new()) }
    }

    pub fn record(&self, kind: &str, ms: u64, bytes: usize, hit: bool, ok: bool) {
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut r = self.recs.lock().unwrap();
        r.push_back(Rec { at, kind: kind.to_string(), ms, bytes, hit, ok });
        while r.len() > KEEP {
            r.pop_front();
        }
    }

    pub fn summary(&self) -> Value {
        let r: Vec<Rec> = self.recs.lock().unwrap().iter().cloned().collect();
        let segs: Vec<&Rec> = r.iter().filter(|x| x.kind == "seg" && x.bytes > 64 * 1024).collect();
        let hits = segs.iter().filter(|x| x.hit).count();
        let mut miss_ms: Vec<u64> = segs.iter().filter(|x| !x.hit && x.ok).map(|x| x.ms).collect();
        miss_ms.sort_unstable();
        let mut miss_rate: Vec<u64> = segs
            .iter()
            .filter(|x| !x.hit && x.ok && x.ms > 0)
            .map(|x| (x.bytes as u64 * 8 / 1000) / x.ms.max(1)) // Mbps
            .collect();
        miss_rate.sort_unstable();
        json!({
            "说明": "seg = 视频分片（>64KB）；命中 = 从服务器缓存直接给（预取/预读命中）；上游耗时 = 未命中时服务器去上游取一段的时间",
            "最近请求数": r.len(),
            "视频分片数": segs.len(),
            "缓存命中率": if segs.is_empty() { "—".to_string() } else { format!("{:.0}%", hits as f64 * 100.0 / segs.len() as f64) },
            "未命中_上游耗时_ms": { "p50": pct(&miss_ms, 0.5), "p90": pct(&miss_ms, 0.9), "max": miss_ms.last().copied().unwrap_or(0) },
            "未命中_上游速度_Mbps": { "p50": pct(&miss_rate, 0.5), "p10": pct(&miss_rate, 0.1) },
            "平均分片大小_KB": if segs.is_empty() { 0 } else { segs.iter().map(|x| x.bytes).sum::<usize>() / segs.len() / 1024 },
            "失败数": r.iter().filter(|x| !x.ok).count(),
            "最早记录": r.first().map(|x| x.at).unwrap_or(0),
        })
    }
}
