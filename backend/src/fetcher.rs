use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::Client;
use tracing::{info, warn};

use crate::models::{MonosansProxy, Proxy};

/// Attempts per source per cycle; raw.githubusercontent.com drops requests intermittently.
const FETCH_ATTEMPTS: u32 = 3;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_secs(3), Duration::from_secs(8)];
/// How long a failed source keeps serving its last good list before it is dropped.
pub const LAST_GOOD_MAX_AGE: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone, Copy, Debug)]
enum Format {
    Monosans,
    /// `host:port` per line, all of one protocol.
    PlainList(&'static str),
}

struct Source {
    name: &'static str,
    origin: &'static str,
    url: &'static str,
    format: Format,
}

const SOURCES: &[Source] = &[
    Source {
        name: "monosans",
        origin: "monosans",
        url: "https://raw.githubusercontent.com/monosans/proxy-list/main/proxies.json",
        format: Format::Monosans,
    },
    Source {
        name: "TheSpeedX http",
        origin: "thespeedx",
        url: "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/http.txt",
        format: Format::PlainList("http"),
    },
    Source {
        name: "TheSpeedX socks4",
        origin: "thespeedx",
        url: "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/socks4.txt",
        format: Format::PlainList("socks4"),
    },
    Source {
        name: "TheSpeedX socks5",
        origin: "thespeedx",
        url: "https://raw.githubusercontent.com/TheSpeedX/PROXY-List/master/socks5.txt",
        format: Format::PlainList("socks5"),
    },
    Source {
        name: "hookzof SOCKS5",
        origin: "hookzof",
        url: "https://raw.githubusercontent.com/hookzof/socks5_list/master/proxy.txt",
        format: Format::PlainList("socks5"),
    },
];

/// One proxy entry as reported by a single source, before deduplication.
#[derive(Clone, Debug, PartialEq)]
pub struct RawProxy {
    pub host: String,
    pub port: u16,
    pub protocol: String,
    pub country: String,
    pub country_name: String,
    pub city: String,
    pub org: String,
    pub latency: Option<u32>,
    pub alive: Option<bool>,
}

impl RawProxy {
    fn bare(host: &str, port: u16, protocol: &str) -> Self {
        RawProxy {
            host: host.to_string(),
            port,
            protocol: protocol.to_string(),
            country: "UN".to_string(),
            country_name: "Unknown".to_string(),
            city: String::new(),
            org: String::new(),
            latency: None,
            alive: None,
        }
    }
}

struct CachedSource {
    entries: Vec<RawProxy>,
    fetched_at: Instant,
}

/// Aggregates all sources and remembers each source's last good list, so a
/// transient fetch failure of one source does not wipe its proxies.
#[derive(Default)]
pub struct Fetcher {
    cache: HashMap<&'static str, CachedSource>,
}

impl Fetcher {
    pub async fn fetch_all_proxies(&mut self, client: &Client) -> Vec<Proxy> {
        info!("[Fetcher] Starting proxy list aggregation...");
        let results =
            futures::future::join_all(SOURCES.iter().map(|s| fetch_with_retry(client, s))).await;

        let mut per_source: Vec<(&'static str, Vec<RawProxy>)> = Vec::with_capacity(SOURCES.len());
        for (src, result) in SOURCES.iter().zip(results) {
            let entries = self.resolve(src.name, result, Instant::now());
            per_source.push((src.origin, entries));
        }

        let merged = merge_sources(&per_source);
        info!(
            "[Fetcher] Completed aggregation. Total unique proxies: {}",
            merged.len()
        );
        merged
    }

    /// Store a successful result, or fall back to the last good list (if fresh enough) on failure.
    fn resolve(
        &mut self,
        name: &'static str,
        result: Result<Vec<RawProxy>, String>,
        now: Instant,
    ) -> Vec<RawProxy> {
        match result {
            Ok(entries) => {
                info!("[Fetcher] {} parsed: {} proxies", name, entries.len());
                self.cache.insert(
                    name,
                    CachedSource {
                        entries: entries.clone(),
                        fetched_at: now,
                    },
                );
                entries
            }
            Err(e) => {
                match self.cache.get(name) {
                    Some(c) if now.duration_since(c.fetched_at) <= LAST_GOOD_MAX_AGE => {
                        warn!(
                        "[Fetcher] {} failed ({}); keeping last good list: {} proxies from {}s ago",
                        name,
                        e,
                        c.entries.len(),
                        now.duration_since(c.fetched_at).as_secs()
                    );
                        c.entries.clone()
                    }
                    Some(_) => {
                        warn!("[Fetcher] {} failed ({}); last good list is older than {}h, dropping it", name, e, LAST_GOOD_MAX_AGE.as_secs() / 3600);
                        self.cache.remove(name);
                        Vec::new()
                    }
                    None => {
                        warn!(
                            "[Fetcher] {} failed ({}); no previous list to fall back on",
                            name, e
                        );
                        Vec::new()
                    }
                }
            }
        }
    }
}

async fn fetch_with_retry(client: &Client, src: &Source) -> Result<Vec<RawProxy>, String> {
    let mut last_err = String::new();
    for attempt in 1..=FETCH_ATTEMPTS {
        match fetch_once(client, src).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = format!("attempt {}/{}: {}", attempt, FETCH_ATTEMPTS, e);
                if attempt < FETCH_ATTEMPTS {
                    warn!("[Fetcher] {} {}; retrying", src.name, last_err);
                    tokio::time::sleep(RETRY_BACKOFF[(attempt - 1) as usize]).await;
                }
            }
        }
    }
    Err(last_err)
}

async fn fetch_once(client: &Client, src: &Source) -> Result<Vec<RawProxy>, String> {
    let resp = client
        .get(src.url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("{:?}", e.source_chain()))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("body read: {}", e))?;
    let entries = match src.format {
        Format::Monosans => parse_monosans(&body)?,
        Format::PlainList(proto) => parse_plain_list(&body, proto),
    };
    if entries.is_empty() {
        return Err("response contained no proxies".to_string());
    }
    Ok(entries)
}

/// reqwest's Display hides the underlying cause ("error sending request for url");
/// include the source chain so DNS/TLS/timeout failures are distinguishable in logs.
trait SourceChain {
    fn source_chain(&self) -> String;
}

impl SourceChain for reqwest::Error {
    fn source_chain(&self) -> String {
        let mut out = self.to_string();
        let mut cur = std::error::Error::source(self);
        while let Some(s) = cur {
            out.push_str(": ");
            out.push_str(&s.to_string());
            cur = s.source();
        }
        out
    }
}

pub fn parse_plain_list(text: &str, proto: &str) -> Vec<RawProxy> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (h, p) = l.rsplit_once(':')?;
            let port = p.trim().parse::<u16>().ok()?;
            Some(RawProxy::bare(h.trim(), port, proto))
        })
        .collect()
}

pub fn parse_monosans(body: &str) -> Result<Vec<RawProxy>, String> {
    let items: Vec<MonosansProxy> =
        serde_json::from_str(body).map_err(|e| format!("JSON parse: {}", e))?;
    Ok(items
        .into_iter()
        .map(|item| {
            let country_obj = item.geolocation.as_ref().and_then(|g| g.country.as_ref());
            let country = country_obj
                .and_then(|c| c.iso_code.clone())
                .unwrap_or_else(|| "UN".to_string())
                .to_uppercase();
            let country_name = country_obj
                .and_then(|c| c.names.as_ref())
                .and_then(|n| n.get("en").cloned())
                .unwrap_or_else(|| "Unknown".to_string());
            let city = item
                .geolocation
                .as_ref()
                .and_then(|g| g.city.as_ref())
                .and_then(|c| c.names.as_ref())
                .and_then(|n| n.get("en").cloned())
                .unwrap_or_default();
            let org = item
                .asn
                .as_ref()
                .and_then(|a| a.autonomous_system_organization.clone())
                .unwrap_or_default();
            RawProxy {
                host: item.host,
                port: item.port,
                protocol: item.protocol,
                country,
                country_name,
                city,
                org,
                latency: item.timeout.map(|t| (t * 1000.0).round() as u32),
                alive: Some(true),
            }
        })
        .collect())
}

/// Deduplicate by host:port, merging protocols, sources and the first known geo/org data.
pub fn merge_sources(per_source: &[(&str, Vec<RawProxy>)]) -> Vec<Proxy> {
    let mut map: HashMap<(String, u16), Proxy> = HashMap::new();
    for (origin, entries) in per_source {
        let source = origin.to_string();
        for e in entries {
            let host = e.host.trim();
            if host.is_empty() || e.port == 0 {
                continue;
            }
            let proto = e.protocol.to_lowercase();
            match map.get_mut(&(host.to_string(), e.port)) {
                Some(existing) => {
                    if !existing.protocols.contains(&proto) {
                        existing.protocols.push(proto);
                    }
                    if existing.country == "UN" && e.country != "UN" {
                        existing.country = e.country.clone();
                        if !e.country_name.is_empty() {
                            existing.country_name = e.country_name.clone();
                        }
                        if existing.city.is_empty() {
                            existing.city = e.city.clone();
                        }
                    }
                    if existing.org.is_empty() && !e.org.is_empty() {
                        existing.org = e.org.clone();
                    }
                    if !existing.sources.contains(&source) {
                        existing.sources.push(source.clone());
                    }
                }
                None => {
                    map.insert(
                        (host.to_string(), e.port),
                        Proxy {
                            id: format!("{}:{}", host, e.port),
                            host: host.to_string(),
                            port: e.port,
                            protocols: vec![proto],
                            country: e.country.clone(),
                            country_name: e.country_name.clone(),
                            city: e.city.clone(),
                            org: e.org.clone(),
                            latency: e.latency,
                            alive: e.alive,
                            last_checked: None,
                            sources: vec![source.clone()],
                        },
                    );
                }
            }
        }
    }
    map.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(host: &str, port: u16, proto: &str) -> RawProxy {
        RawProxy::bare(host, port, proto)
    }

    #[test]
    fn plain_list_skips_comments_and_bad_lines() {
        let v = parse_plain_list(
            "# hdr\n1.2.3.4:8080\n\nbad\n5.6.7.8:notaport\n 9.9.9.9:1080 \n",
            "http",
        );
        assert_eq!(
            v,
            vec![raw("1.2.3.4", 8080, "http"), raw("9.9.9.9", 1080, "http")]
        );
    }

    #[test]
    fn monosans_parses_geo() {
        let body = r#"[{"protocol":"socks4","host":"31.148.13.96","port":1080,"timeout":0.12,
            "asn":{"autonomous_system_organization":"AZIMUT"},
            "geolocation":{"country":{"iso_code":"ru","names":{"en":"Russia"}},"city":{"names":{"en":"Moscow"}}}}]"#;
        let v = parse_monosans(body).unwrap();
        assert_eq!(v[0].country, "RU");
        assert_eq!(v[0].country_name, "Russia");
        assert_eq!(v[0].latency, Some(120));
        assert!(parse_monosans("<html>").is_err());
    }

    #[test]
    fn failed_source_keeps_last_good_list() {
        let mut f = Fetcher::default();
        let t0 = Instant::now();
        let good = vec![raw("1.1.1.1", 80, "http"), raw("2.2.2.2", 8080, "http")];
        assert_eq!(f.resolve("TheSpeedX http", Ok(good.clone()), t0), good);

        let after_fail = f.resolve(
            "TheSpeedX http",
            Err("error sending request".into()),
            t0 + Duration::from_secs(900),
        );
        assert_eq!(
            after_fail, good,
            "a failed fetch must not wipe the protocol"
        );

        // Other sources are unaffected and a source with no history yields nothing.
        assert!(f.resolve("monosans", Err("boom".into()), t0).is_empty());
    }

    #[test]
    fn last_good_list_expires() {
        let mut f = Fetcher::default();
        let t0 = Instant::now();
        f.resolve(
            "hookzof SOCKS5",
            Ok(vec![raw("3.3.3.3", 1080, "socks5")]),
            t0,
        );
        let later = t0 + LAST_GOOD_MAX_AGE + Duration::from_secs(1);
        assert!(f
            .resolve("hookzof SOCKS5", Err("down".into()), later)
            .is_empty());
        assert!(f
            .resolve("hookzof SOCKS5", Err("down".into()), later)
            .is_empty());
    }

    #[test]
    fn merge_dedups_and_combines_protocols_and_geo() {
        let mut geo = raw("1.1.1.1", 80, "socks4");
        geo.country = "AU".into();
        geo.country_name = "Australia".into();
        let merged = merge_sources(&[
            (
                "thespeedx",
                vec![raw("1.1.1.1", 80, "http"), raw("2.2.2.2", 80, "http")],
            ),
            ("monosans", vec![geo]),
        ]);
        assert_eq!(merged.len(), 2);
        let p = merged.iter().find(|p| p.id == "1.1.1.1:80").unwrap();
        assert_eq!(p.protocols, vec!["http", "socks4"]);
        assert_eq!(p.country, "AU");
        assert_eq!(p.sources, vec!["thespeedx", "monosans"]);
    }
}
