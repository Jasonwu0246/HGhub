//! 下一集预取（网页版逐集模式）：浏览器在当前集稳定播放后，把下一集的播放地址发过来，
//! 服务器在后台经同一个媒体代理取回「播放清单 + Key + 开头约 20 秒分片」，落到磁盘缓存。
//! 用户滑到下一集时，/media 的同一请求直接命中缓存，省掉一轮去上游取流的时间。
//!
//! 缓存键 = 媒体种类 + 解码后的上游地址（与浏览器请求 /media/{kind}?u=… 一一对应）。
//! 上限 300MB、单条 30 分钟过期；带 Range 的请求不走缓存。

use crate::{media, MEDIA_PREFIX};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const CAP_BYTES: u64 = 300 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(30 * 60);
/// 预取开头多少秒（按清单 EXTINF 累加）
const AHEAD_SECS: f64 = 20.0;
const MAX_SEGMENTS: usize = 8;
const MAX_RUNNING: usize = 2;

struct Entry {
    file: PathBuf,
    ctype: String,
    size: u64,
    at: Instant,
}

pub struct Prefetch {
    dir: PathBuf,
    map: Mutex<HashMap<String, Entry>>,
    running: Mutex<HashSet<String>>,
    recent: Mutex<HashMap<String, Instant>>,
}

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// 从 `u=…&x=…` 里取出解码后的 u
fn upstream_of(query: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "u").map(|(_, v)| v.into_owned())
}

fn cache_key(kind: &str, upstream: &str) -> String {
    format!("{kind}|{upstream}")
}

impl Prefetch {
    pub fn new(data_dir: &Path) -> Self {
        let dir = data_dir.join("prefetch");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        Self { dir, map: Mutex::new(HashMap::new()), running: Mutex::new(HashSet::new()), recent: Mutex::new(HashMap::new()) }
    }

    /// 命中则返回（正文, Content-Type）
    pub fn get(&self, kind: &str, query: &str) -> Option<(Vec<u8>, String)> {
        let key = cache_key(kind, &upstream_of(query)?);
        let mut map = self.map.lock().unwrap();
        let hit = map.get(&key)?;
        if hit.at.elapsed() > TTL {
            let e = map.remove(&key)?;
            let _ = std::fs::remove_file(e.file);
            return None;
        }
        let body = std::fs::read(&hit.file).ok()?;
        Some((body, hit.ctype.clone()))
    }

    fn put(&self, kind: &str, upstream: &str, body: &[u8], ctype: &str) {
        use sha2::{Digest, Sha256};
        let key = cache_key(kind, upstream);
        let name: String = Sha256::digest(key.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
        let file = self.dir.join(name);
        if std::fs::write(&file, body).is_err() {
            return;
        }
        let mut map = self.map.lock().unwrap();
        map.insert(key, Entry { file, ctype: ctype.to_string(), size: body.len() as u64, at: Instant::now() });
        // 过期清理 + 超上限时从最旧的删起
        let expired: Vec<String> = map.iter().filter(|(_, e)| e.at.elapsed() > TTL).map(|(k, _)| k.clone()).collect();
        for k in expired {
            if let Some(e) = map.remove(&k) {
                let _ = std::fs::remove_file(e.file);
            }
        }
        let mut total: u64 = map.values().map(|e| e.size).sum();
        while total > CAP_BYTES {
            let Some(oldest) = map.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) else { break };
            if let Some(e) = map.remove(&oldest) {
                total = total.saturating_sub(e.size);
                let _ = std::fs::remove_file(e.file);
            }
        }
    }

    /// 经媒体代理取一次并缓存；返回正文（清单要接着解析）
    async fn fetch_put(&self, kind: &str, upstream: &str) -> Option<Vec<u8>> {
        let resp = media::handle(&format!("/{kind}"), &format!("u={}", enc(upstream)), MEDIA_PREFIX).await;
        if !resp.status().is_success() {
            return None;
        }
        let ctype = resp
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let body = resp.into_body();
        self.put(kind, upstream, &body, &ctype);
        Some(body)
    }

    /// 后台预取：同一地址 10 分钟内只做一次；同时最多 2 个
    pub fn spawn(self: &std::sync::Arc<Self>, master: String) -> &'static str {
        {
            let mut recent = self.recent.lock().unwrap();
            recent.retain(|_, t| t.elapsed() < Duration::from_secs(600));
            if recent.contains_key(&master) {
                return "recent";
            }
            let mut running = self.running.lock().unwrap();
            if running.len() >= MAX_RUNNING {
                return "busy";
            }
            running.insert(master.clone());
            recent.insert(master.clone(), Instant::now());
        }
        let me = self.clone();
        tokio::spawn(async move {
            me.run(&master).await;
            me.running.lock().unwrap().remove(&master);
        });
        "started"
    }

    async fn run(&self, master: &str) {
        let Some(body) = self.fetch_put("hls", master).await else { return };
        let mut text = String::from_utf8_lossy(&body).into_owned();
        // 主清单：取第一个子清单（播放器起播通常先用清单里的第一路）
        if text.contains("#EXT-X-STREAM-INF") {
            let Some(variant) = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string) else {
                return;
            };
            let Some(up) = local_upstream(&variant) else { return };
            let Some(b) = self.fetch_put("seg", &up).await else { return };
            text = String::from_utf8_lossy(&b).into_owned();
        }
        // 媒体清单：Key / 初始化段 + 开头若干分片
        let mut acc = 0.0;
        let mut segs = Vec::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with("#EXT-X-KEY") || line.starts_with("#EXT-X-MAP") {
                if let Some(up) = attr_uri(line).and_then(local_upstream) {
                    let _ = self.fetch_put("seg", &up).await;
                }
            } else if let Some(d) = line.strip_prefix("#EXTINF:") {
                acc += d.split(',').next().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0);
            } else if !line.is_empty() && !line.starts_with('#') {
                if let Some(up) = local_upstream(line) {
                    segs.push(up);
                }
                if acc >= AHEAD_SECS || segs.len() >= MAX_SEGMENTS {
                    break;
                }
            }
        }
        for up in segs {
            if self.fetch_put("seg", &up).await.is_none() {
                break;
            }
        }
    }
}

/// `/media/seg?u=…` → 解码后的上游地址
fn local_upstream(local: &str) -> Option<String> {
    let rest = local.strip_prefix(MEDIA_PREFIX)?;
    let (_, query) = rest.split_once('?')?;
    upstream_of(query)
}

fn attr_uri(line: &str) -> Option<&str> {
    let i = line.find("URI=\"")? + 5;
    let rest = &line[i..];
    Some(&rest[..rest.find('"')?])
}
