//! Finding the addresses of Oviora's and PSN's servers on lines whose DNS loses queries: some internet providers answer plain DNS
//! themselves and drop part of it, and one lost name used to end the whole PSN connection. The system's own lookup
//! goes first; when it stays silent or fails, encrypted DNS is asked as well and the first answer counts.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// The system's lookup alone until then
const HEAD_START: Duration = Duration::from_millis(1500);
/// A name nobody knows until then does not resolve
const BUDGET: Duration = Duration::from_secs(8);
/// By address: these need no name themselves
const DOH: [&str; 2] = ["https://1.1.1.1/dns-query", "https://8.8.8.8/resolve"];

/// The addresses of `host`, empty when neither way found it.
pub async fn lookup(host: &str) -> Vec<IpAddr> {
    lookup_with(system(host), || encrypted(host)).await
}

async fn lookup_with<S, E>(system: S, encrypted: impl FnOnce() -> E) -> Vec<IpAddr>
where
    S: Future<Output = Vec<IpAddr>>,
    E: Future<Output = Vec<IpAddr>>,
{
    let both = async {
        tokio::pin!(system);
        let asked = tokio::time::timeout(HEAD_START, &mut system).await;
        if let Ok(a) = &asked
            && !a.is_empty()
        {
            return a.clone();
        }
        let encrypted = encrypted();
        tokio::pin!(encrypted);
        if asked.is_ok() {
            return encrypted.await;
        }
        tokio::select! {
            a = &mut system => if a.is_empty() { encrypted.await } else { a },
            a = &mut encrypted => if a.is_empty() { system.await } else { a },
        }
    };
    tokio::time::timeout(BUDGET, both).await.unwrap_or_default()
}

async fn system(host: &str) -> Vec<IpAddr> {
    tokio::net::lookup_host((host, 0)).await.map(|a| a.map(|a| a.ip()).collect()).unwrap_or_default()
}

async fn encrypted(host: &str) -> Vec<IpAddr> {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(3)).build() else { return Vec::new() };
    for server in DOH {
        let asked = client.get(format!("{server}?name={host}&type=A")).header("Accept", "application/dns-json").send().await;
        if let Ok(r) = asked
            && let Ok(text) = r.text().await
        {
            let found = answers(&text);
            if !found.is_empty() {
                return found;
            }
        }
    }
    Vec::new()
}

/// The addresses in a DNS answer as JSON (record type 1; the names on the way to them are skipped).
fn answers(json: &str) -> Vec<IpAddr> {
    let Ok(j) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let Some(list) = j.get("Answer").and_then(|a| a.as_array()) else { return Vec::new() };
    list.iter()
        .filter(|a| a.get("type").and_then(|t| t.as_i64()) == Some(1))
        .filter_map(|a| a.get("data")?.as_str()?.parse::<Ipv4Addr>().ok())
        .map(IpAddr::V4)
        .collect()
}

/// For reqwest: every request of its client finds its server this way.
pub struct Names;

impl reqwest::dns::Resolve for Names {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = lookup(name.as_str()).await;
            if found.is_empty() {
                return Err("name not found".into());
            }
            Ok(Box::new(found.into_iter().map(|ip| SocketAddr::new(ip, 0))) as reqwest::dns::Addrs)
        })
    }
}

/// A TCP connection to `host`, trying its addresses in turn.
pub async fn connect(host: &str, port: u16) -> Option<tokio::net::TcpStream> {
    for ip in lookup(host).await {
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect((ip, port))).await {
            return Some(s);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    async fn after(ms: u64, a: Vec<IpAddr>) -> Vec<IpAddr> {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        a
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_answer_counts() {
        // The system answers in time: nobody else is asked
        assert_eq!(lookup_with(after(200, vec![A]), || async { panic!("asked") }).await, [A]);
        // Silent or failing: encrypted DNS
        assert_eq!(lookup_with(std::future::pending(), || after(100, vec![B])).await, [B]);
        assert_eq!(lookup_with(after(50, vec![]), || after(100, vec![B])).await, [B]);
        // Slow, and encrypted DNS is blocked: the system's answer still counts
        assert_eq!(lookup_with(after(4000, vec![A]), || after(100, vec![])).await, [A]);
        // Nobody: given up, not waited for
        let t = tokio::time::Instant::now();
        assert!(lookup_with(std::future::pending(), std::future::pending).await.is_empty());
        assert_eq!(t.elapsed(), BUDGET);
    }

    #[test]
    fn addresses_of_an_answer() {
        let json = r#"{"Status":0,"Answer":[{"name":"a","type":5,"data":"b."},{"name":"b","type":1,"data":"192.0.2.1"}]}"#;
        assert_eq!(answers(json), [A]);
        assert!(answers(r#"{"Status":3}"#).is_empty());
        assert!(answers("<html>").is_empty());
    }
}
