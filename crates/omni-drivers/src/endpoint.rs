//! `host[:port][/database]` endpoints shared by the network drivers.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEndpoint {
    pub host: String,
    pub port: Option<u16>,
    pub database: Option<String>,
}

pub fn parse_host_endpoint(endpoint: &str) -> HostEndpoint {
    let endpoint = endpoint.trim();
    let (host_port, db) = match endpoint.split_once('/') {
        Some((hp, db)) => (hp, Some(db.trim()).filter(|d| !d.is_empty()).map(str::to_string)),
        None => (endpoint, None),
    };
    // [ipv6]:port
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, p)) => (h.to_string(), p.strip_prefix(':').and_then(|p| p.parse().ok())),
            None => (rest.to_string(), None),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h.to_string(), p.parse().ok()),
            _ => (host_port.to_string(), None),
        }
    };
    HostEndpoint { host: if host.is_empty() { "localhost".into() } else { host }, port, database: db }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forms() {
        assert_eq!(
            parse_host_endpoint("db.local:5433/app"),
            HostEndpoint { host: "db.local".into(), port: Some(5433), database: Some("app".into()) }
        );
        assert_eq!(parse_host_endpoint("h/db").port, None);
        assert_eq!(parse_host_endpoint("[::1]:1433").host, "::1");
        assert_eq!(parse_host_endpoint("[::1]:1433").port, Some(1433));
        assert_eq!(parse_host_endpoint("").host, "localhost");
    }
}
