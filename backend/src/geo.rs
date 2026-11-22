//! Offline IPv4 -> country lookup.
//!
//! Data: the `geo-whois-asn-country` IPv4 CSV from sapics/ip-location-db (CC0),
//! rows of `start_ip_num,end_ip_num,CC`. Kept as a sorted Vec of ranges
//! (~335k rows, ~4 MB in memory) and searched with binary search.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use reqwest::Client;
use tracing::{info, warn};

pub const DEFAULT_DB_FILE: &str = "geo-ipv4.csv";
pub const DEFAULT_DB_URL: &str = "https://cdn.jsdelivr.net/npm/@ip-location-db/geo-whois-asn-country/geo-whois-asn-country-ipv4-num.csv";
/// The upstream DB is rebuilt daily; refreshing weekly is plenty for country data.
pub const DB_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// A real database has ~335k rows; anything far below that is a truncated or wrong file.
const MIN_VALID_RANGES: usize = 100_000;

static COUNTRY_NAMES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

pub fn country_name(code: &str) -> Option<&'static str> {
    COUNTRY_NAMES
        .get_or_init(|| {
            include_str!("../data/country_names.tsv")
                .lines()
                .filter_map(|l| l.split_once('\t'))
                .collect()
        })
        .get(code)
        .copied()
}

pub struct GeoDb {
    starts: Vec<u32>,
    ends: Vec<u32>,
    codes: Vec<[u8; 2]>,
}

impl GeoDb {
    pub fn parse(csv: &str) -> Result<GeoDb, String> {
        let mut rows: Vec<(u32, u32, [u8; 2])> = Vec::with_capacity(340_000);
        for (n, line) in csv.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut it = line.split(',');
            let (Some(s), Some(e), Some(c)) = (it.next(), it.next(), it.next()) else {
                return Err(format!("line {}: expected 3 columns", n + 1));
            };
            let start: u32 = s
                .parse()
                .map_err(|_| format!("line {}: bad start", n + 1))?;
            let end: u32 = e.parse().map_err(|_| format!("line {}: bad end", n + 1))?;
            let c = c.trim().as_bytes();
            if c.len() != 2 || end < start {
                return Err(format!("line {}: bad range or country code", n + 1));
            }
            rows.push((
                start,
                end,
                [c[0].to_ascii_uppercase(), c[1].to_ascii_uppercase()],
            ));
        }
        if rows.is_empty() {
            return Err("no rows".into());
        }
        rows.sort_unstable_by_key(|r| r.0);
        Ok(GeoDb {
            starts: rows.iter().map(|r| r.0).collect(),
            ends: rows.iter().map(|r| r.1).collect(),
            codes: rows.iter().map(|r| r.2).collect(),
        })
    }

    pub fn len(&self) -> usize {
        self.starts.len()
    }

    /// Country code for an IPv4 literal; None for hostnames, IPv6 or unallocated space.
    pub fn lookup(&self, host: &str) -> Option<&str> {
        let ip: Ipv4Addr = host.trim().parse().ok()?;
        let n = u32::from(ip);
        let idx = self.starts.partition_point(|&s| s <= n).checked_sub(1)?;
        if n <= self.ends[idx] {
            std::str::from_utf8(&self.codes[idx]).ok()
        } else {
            None
        }
    }
}

fn file_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn load_file(path: &Path) -> Result<GeoDb, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {}", path.display(), e))?;
    let db = GeoDb::parse(&text)?;
    if db.len() < MIN_VALID_RANGES {
        return Err(format!("{} has only {} ranges", path.display(), db.len()));
    }
    Ok(db)
}

async fn download(client: &Client, url: &str, path: &Path) -> Result<GeoDb, String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .map_err(|e| format!("request: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| format!("body: {}", e))?;
    let db = GeoDb::parse(&text)?;
    if db.len() < MIN_VALID_RANGES {
        return Err(format!("download has only {} ranges", db.len()));
    }
    // Validate before replacing the on-disk copy, then swap atomically.
    let tmp = path.with_extension("csv.tmp");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {}", e))?;
    Ok(db)
}

pub fn db_path() -> PathBuf {
    std::env::var("GEO_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_DB_FILE))
}

/// Whether the on-disk DB is missing or older than DB_MAX_AGE.
pub fn needs_refresh(path: &Path) -> bool {
    file_age(path).is_none_or(|age| age > DB_MAX_AGE)
}

/// Load the geo DB, downloading it when missing or stale. Falls back to the
/// existing file when the download fails. Returns None (and logs) when no
/// usable DB exists; callers then keep source-provided countries only.
pub async fn load_or_download(client: &Client) -> Option<GeoDb> {
    let path = db_path();
    let url = std::env::var("GEO_DB_URL").unwrap_or_else(|_| DEFAULT_DB_URL.to_string());

    if needs_refresh(&path) {
        match download(client, &url, &path).await {
            Ok(db) => {
                info!(
                    "[Geo] Downloaded IPv4 country DB: {} ranges -> {}",
                    db.len(),
                    path.display()
                );
                return Some(db);
            }
            Err(e) => warn!("[Geo] DB download from {} failed: {}", url, e),
        }
    }
    match load_file(&path) {
        Ok(db) => {
            info!(
                "[Geo] Loaded IPv4 country DB: {} ranges from {}",
                db.len(),
                path.display()
            );
            Some(db)
        }
        Err(e) => {
            warn!(
                "[Geo] No usable geo DB ({}); proxies without source geodata will be labelled UN",
                e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "16777216,16777471,AU\n134744064,134744319,US\n16777472,16778239,cn\n";

    #[test]
    fn lookup_hits_range_bounds() {
        let db = GeoDb::parse(SAMPLE).unwrap();
        assert_eq!(db.lookup("1.0.0.0"), Some("AU"));
        assert_eq!(db.lookup("1.0.0.255"), Some("AU"));
        assert_eq!(db.lookup("1.0.1.0"), Some("CN"));
        assert_eq!(db.lookup("8.8.8.8"), Some("US"));
    }

    #[test]
    fn lookup_misses_gaps_and_non_ipv4() {
        let db = GeoDb::parse(SAMPLE).unwrap();
        assert_eq!(db.lookup("0.0.0.1"), None);
        assert_eq!(db.lookup("1.0.4.0"), None);
        assert_eq!(db.lookup("255.255.255.255"), None);
        assert_eq!(db.lookup("example.com"), None);
        assert_eq!(db.lookup("::1"), None);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(GeoDb::parse("").is_err());
        assert!(GeoDb::parse("<html>404</html>").is_err());
        assert!(GeoDb::parse("5,1,US").is_err());
    }

    #[test]
    fn country_names_resolve() {
        assert_eq!(country_name("DE"), Some("Germany"));
        assert_eq!(country_name("XK"), Some("Kosovo"));
        assert_eq!(country_name("UN"), None);
    }
}
