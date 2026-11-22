use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::info;

use crate::models::Proxy;

/// Result of one TCP probe, keyed by proxy id so it can be applied to a list
/// that was replaced while probing was in progress.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeResult {
    pub alive: bool,
    pub latency: Option<u32>,
    pub checked_at: u64,
}

/// Probe a single proxy's host:port over TCP
pub async fn probe_proxy(host: &str, port: u16, timeout_duration: Duration) -> (bool, Option<u32>) {
    let start = Instant::now();
    match timeout(timeout_duration, TcpStream::connect((host, port))).await {
        Ok(Ok(_stream)) => (true, Some(start.elapsed().as_millis() as u32)),
        _ => (false, None),
    }
}

/// Probe every target with at most `concurrency` connections in flight.
/// Targets are streamed, so only `concurrency` tasks exist at a time.
pub async fn probe_all(
    targets: Vec<(String, String, u16)>,
    concurrency: usize,
    timeout_duration: Duration,
) -> HashMap<String, ProbeResult> {
    let total = targets.len();
    let mut results = HashMap::with_capacity(total);
    let mut probes = stream::iter(targets)
        .map(|(id, host, port)| async move {
            let (alive, latency) = probe_proxy(&host, port, timeout_duration).await;
            (id, alive, latency)
        })
        .buffer_unordered(concurrency.max(1));

    let mut alive_count = 0usize;
    while let Some((id, alive, latency)) = probes.next().await {
        let checked_at = now_ms();
        if alive {
            alive_count += 1;
        }
        results.insert(
            id,
            ProbeResult {
                alive,
                latency,
                checked_at,
            },
        );
        let done = results.len();
        if done % 1000 == 0 || done == total {
            info!(
                "[Checker] Latency probe progress: {}/{} ({} alive so far)",
                done, total, alive_count
            );
        }
    }
    results
}

/// Apply probe results by id; proxies not in `results` keep their current state.
pub fn apply_results(proxies: &mut [Proxy], results: &HashMap<String, ProbeResult>) -> usize {
    let mut applied = 0;
    for p in proxies.iter_mut() {
        if let Some(r) = results.get(&p.id) {
            p.alive = Some(r.alive);
            p.latency = if r.alive { r.latency } else { None };
            p.last_checked = Some(r.checked_at);
            applied += 1;
        }
    }
    applied
}

/// Copy our own previous check results onto a freshly fetched list, so the
/// alive set does not reset to the sources' claims after every refresh.
pub fn carry_over(new_list: &mut [Proxy], old_list: &[Proxy]) -> usize {
    let old: HashMap<&str, &Proxy> = old_list
        .iter()
        .filter(|p| p.last_checked.is_some())
        .map(|p| (p.id.as_str(), p))
        .collect();
    let mut carried = 0;
    for p in new_list.iter_mut() {
        if let Some(o) = old.get(p.id.as_str()) {
            p.alive = o.alive;
            p.latency = o.latency;
            p.last_checked = o.last_checked;
            carried += 1;
        }
    }
    carried
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn proxy(id: &str) -> Proxy {
        let (h, p) = id.rsplit_once(':').unwrap();
        Proxy {
            id: id.into(),
            host: h.into(),
            port: p.parse().unwrap(),
            protocols: vec!["http".into()],
            country: "UN".into(),
            country_name: "Unknown".into(),
            city: String::new(),
            org: String::new(),
            latency: None,
            alive: None,
            last_checked: None,
            sources: vec![],
        }
    }

    #[tokio::test]
    async fn probes_every_target_not_just_first_350() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let _ = listener.accept().await;
            }
        });
        // Bind-then-drop gives a port that is (almost certainly) closed.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let mut targets = Vec::new();
        for i in 0..500 {
            let port = if i % 2 == 0 { open } else { closed };
            targets.push((format!("t{}", i), "127.0.0.1".to_string(), port));
        }
        let results = probe_all(targets, 16, Duration::from_secs(2)).await;
        assert_eq!(results.len(), 500);
        assert_eq!(results.values().filter(|r| r.alive).count(), 250);
        assert!(results["t0"].latency.is_some());
        assert_eq!(results["t1"].latency, None);
    }

    #[test]
    fn apply_by_id_ignores_reordered_or_new_entries() {
        let mut list = vec![
            proxy("2.2.2.2:80"),
            proxy("1.1.1.1:80"),
            proxy("3.3.3.3:80"),
        ];
        let mut results = HashMap::new();
        results.insert(
            "1.1.1.1:80".to_string(),
            ProbeResult {
                alive: true,
                latency: Some(42),
                checked_at: 7,
            },
        );
        results.insert(
            "2.2.2.2:80".to_string(),
            ProbeResult {
                alive: false,
                latency: None,
                checked_at: 7,
            },
        );
        assert_eq!(apply_results(&mut list, &results), 2);
        assert_eq!(list[1].alive, Some(true));
        assert_eq!(list[1].latency, Some(42));
        assert_eq!(list[0].alive, Some(false));
        assert_eq!(list[2].alive, None);
    }

    #[test]
    fn carry_over_keeps_checked_state() {
        let mut old = vec![proxy("1.1.1.1:80"), proxy("9.9.9.9:80")];
        old[0].alive = Some(true);
        old[0].latency = Some(10);
        old[0].last_checked = Some(5);
        let mut new = vec![proxy("1.1.1.1:80"), proxy("4.4.4.4:80")];
        assert_eq!(carry_over(&mut new, &old), 1);
        assert_eq!(new[0].alive, Some(true));
        assert_eq!(new[1].alive, None);
    }
}
