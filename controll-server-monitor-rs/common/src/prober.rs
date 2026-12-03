use crate::models::{ProbeResult, Site};
use crate::now_iso;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// Reverse-DNS answers (including "no name set") are remembered for this long,
/// so the lookup isn't repeated on every probe. A site that moves to another
/// server answers from a different IP, which is looked up fresh.
const REVERSE_DNS_TTL: Duration = Duration::from_secs(3600);
const REVERSE_DNS_TIMEOUT: Duration = Duration::from_secs(3);

static REVERSE_DNS_CACHE: OnceLock<Mutex<HashMap<IpAddr, (Instant, Option<String>)>>> = OnceLock::new();

/// Best-effort reverse-DNS name for `ip`; `None` when the host hasn't set one
/// or the lookup is slow/fails.
async fn reverse_dns(ip: IpAddr) -> Option<String> {
    let cache = REVERSE_DNS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((at, name)) = cache.lock().unwrap().get(&ip) {
        if at.elapsed() < REVERSE_DNS_TTL {
            return name.clone();
        }
    }

    let lookup = tokio::task::spawn_blocking(move || dns_lookup::lookup_addr(&ip));
    let name = match tokio::time::timeout(REVERSE_DNS_TIMEOUT, lookup).await {
        Ok(Ok(Ok(host))) => Some(host.trim().to_string())
            .filter(|h| !h.is_empty() && h.parse::<IpAddr>().is_err()),
        _ => None,
    };

    cache.lock().unwrap().insert(ip, (Instant::now(), name.clone()));
    name
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("failed to build HTTP client")
}

pub async fn probe(id: i64, label: &str, endpoint_url: &str, api_key: &str) -> ProbeResult {
    let probed_at = now_iso();
    let response = client()
        .get(endpoint_url)
        .header("X-CSST-Api-Key", api_key)
        .header("Accept", "application/json")
        .send()
        .await;

    let response = match response {
        Ok(r) => r,
        Err(err) => {
            return ProbeResult {
                id,
                label: label.to_string(),
                ok: false,
                http_code: 0,
                error: Some(describe_reqwest_error(&err)),
                data: None,
                probed_at,
                server_ip: None,
                server_name: None,
            };
        }
    };

    let remote_ip = response.remote_addr().map(|addr| addr.ip());
    let server_name = match remote_ip {
        Some(ip) => reverse_dns(ip).await,
        None => None,
    };
    let server_ip = remote_ip.map(|ip| ip.to_string());

    let http_code = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    let decoded: Option<serde_json::Value> = serde_json::from_str(&body).ok();

    if http_code != 200 || decoded.is_none() {
        let message = decoded
            .as_ref()
            .and_then(|v| v.get("message"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Unexpected response (HTTP {})", http_code));

        return ProbeResult {
            id,
            label: label.to_string(),
            ok: false,
            http_code,
            error: Some(message),
            data: None,
            probed_at,
            server_ip,
            server_name,
        };
    }

    ProbeResult {
        id,
        label: label.to_string(),
        ok: true,
        http_code,
        error: None,
        data: decoded,
        probed_at,
        server_ip,
        server_name,
    }
}

fn describe_reqwest_error(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "Connection timed out".to_string()
    } else if err.is_connect() {
        format!("Connection failed: {}", err)
    } else {
        err.to_string()
    }
}

pub async fn probe_all(sites: Vec<Site>) -> Vec<ProbeResult> {
    let mut set = JoinSet::new();
    for (index, site) in sites.into_iter().enumerate() {
        let delay = crate::SITE_REQUEST_STAGGER * index as u32;
        set.spawn(async move {
            tokio::time::sleep(delay).await;
            probe(site.id, &site.label, &site.endpoint_url, &site.api_key).await
        });
    }

    let mut results = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(result) = res {
            results.push(result);
        }
    }

    results.sort_by_key(|r| r.id);
    results
}

/// Looks up a WordPress site's own configured name (Settings → General →
/// Site Title) via the standard, unauthenticated `/wp-json/` index route, so
/// the Setup screen can suggest a Label instead of making the user retype
/// something WordPress already knows. Best-effort only: `None` on any
/// failure (unreachable site, non-JSON response, REST API locked down,
/// missing/blank `name` field) — the caller falls back to leaving the Label
/// field for the user to fill in themselves.
pub async fn fetch_site_name(endpoint_url: &str) -> Option<String> {
    let origin = crate::derive_origin(endpoint_url)?;
    let index_url = format!("{origin}wp-json/");

    let response = client()
        .get(&index_url)
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let body: serde_json::Value = response.json().await.ok()?;
    body.get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
