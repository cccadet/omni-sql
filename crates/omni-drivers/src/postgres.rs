//! PostgreSQL and the databases that speak its protocol (CockroachDB,
//! YugabyteDB, TimescaleDB, Supabase, Neon) through tokio-postgres (binary
//! protocol). TLS follows libpq's sslmode; cancel uses the protocol's
//! CancelRequest.
//!
//! Catalog queries go through [`PgConnection::rows`], which leaves no named
//! statement on the server, so they also work behind a transaction pooler.

use std::error::Error as StdError;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use async_trait::async_trait;
use futures::{pin_mut, TryStreamExt};
use omni_core::*;
use postgres_native_tls::MakeTlsConnector;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::types::{FromSql, Kind as PgKind, ToSql, Type};
use tokio_postgres::{Row, SimpleQueryMessage};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;

/// Connect, TLS and login together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled statement may take to stop. With the waits after it,
/// `execute` returns within the engine's 3 s grace.
const CANCEL_WAIT: Duration = Duration::from_secs(2);

pub struct PostgresDriver;

// ───────── connection settings

/// Connection string keys tokio-postgres reads; the rest would make it fail.
const URL_KEYS: &[&str] = &[
    "user", "password", "dbname", "options", "application_name", "sslnegotiation", "host", "hostaddr", "port", "connect_timeout", "tcp_user_timeout",
    "keepalives", "keepalives_idle", "keepalives_interval", "keepalives_retries", "target_session_attrs", "channel_binding", "load_balance_hosts",
];

struct Settings {
    cfg: tokio_postgres::Config,
    verify: bool,
    /// PEM file with the certificate authority to trust besides the system's.
    root_cert: Option<String>,
    /// Behind a transaction pooler that has no prepared statements.
    pooled: bool,
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16)).map(|d| d as u8);
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h << 4) | l);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A connection URL with only the parameters `known`, and the others decoded.
pub(crate) fn split_url_params(url: &str, known: &[&str]) -> (String, Vec<(String, String)>) {
    // A password may hold an unescaped "?"; after the host's "/" it starts the parameters.
    let mut address = url.find("://").map_or(0, |i| i + 3);
    // The credentials go up to the first "@" and may hold "/" and "?" too.
    if let Some(at) = url.find('@')
        && let Some((_, password)) = url.get(address..at).and_then(|u| u.split_once(':'))
        && !password.split('/').next().is_some_and(|port| port.bytes().all(|b| b.is_ascii_digit()))
    {
        address = at + 1;
    }
    let in_path = url[address..].find('?').map(|i| address + i).filter(|q| url[address..*q].contains('/'));
    let from = url.find('@').unwrap_or(0);
    let Some(q) = in_path.or_else(|| url[from..].find('?').map(|i| from + i)) else { return (url.to_string(), vec![]) };
    let (mut kept, mut other) = (Vec::new(), Vec::new());
    for pair in url[q + 1..].split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if known.contains(&key) && pair.contains('=') {
            kept.push(pair);
        } else {
            other.push((key.to_string(), percent_decode(value)));
        }
    }
    let base = &url[..q];
    (if kept.is_empty() { base.to_string() } else { format!("{base}?{}", kept.join("&")) }, other)
}

/// The same for libpq's `key = 'value'` form.
fn split_keywords(text: &str) -> (String, Vec<(String, String)>) {
    let (mut kept, mut other) = (Vec::new(), Vec::new());
    let mut rest = text.trim_start();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim();
        let mut chars = after.trim_start().char_indices().peekable();
        let after = after.trim_start();
        let quoted = chars.next_if(|(_, c)| *c == '\'').is_some();
        let (mut value, mut end) = (String::new(), after.len());
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                value.extend(chars.next().map(|(_, c)| c));
            } else if quoted && c == '\'' || !quoted && c.is_whitespace() {
                end = i + c.len_utf8();
                break;
            } else {
                value.push(c);
            }
        }
        if URL_KEYS.contains(&key) {
            kept.push(format!("{key}='{}'", value.replace('\\', "\\\\").replace('\'', "\\'")));
        } else {
            other.push((key.to_string(), value));
        }
        rest = after[end..].trim_start();
    }
    (kept.join(" "), other)
}

/// Encryption and whether the certificate and host are checked. The options
/// win over the URL; `tls` and a product that needs TLS never go below an
/// encrypted connection.
fn tls_policy(c: &ConnectionConfig, url_mode: Option<&str>) -> (SslMode, bool) {
    let mode = c
        .option_str("sslmode")
        .map(str::to_string)
        .or_else(|| c.option_bool("ssl").map(|b| if b { "require".into() } else { "disable".into() }))
        .or_else(|| url_mode.map(str::to_string))
        .unwrap_or_else(|| "prefer".into());
    let trusted = c.option_bool("trustServerCertificate").unwrap_or(false);
    let (ssl, verify) = match mode.as_str() {
        "disable" => (SslMode::Disable, false),
        "require" => (SslMode::Require, false),
        "verify-ca" | "verify-full" => (SslMode::Require, true),
        _ => (SslMode::Prefer, false),
    };
    let required = c.option_bool("tls") == Some(true) || ssl != SslMode::Require && c.product().is_some_and(|p| p.requires_tls);
    if required { (SslMode::Require, verify || !trusted) } else { (ssl, verify) }
}

fn build_config(p: &ConnectParams) -> Result<Settings> {
    let c = &p.config;
    let mut endpoint = c.endpoint.trim().to_string();
    // host/db?sslmode=require, a URL without its scheme.
    if !endpoint.contains("://") && endpoint.split_once('?').is_some_and(|(address, _)| !address.contains('=')) {
        endpoint = format!("postgresql://{endpoint}");
    }
    let port = c.product().map_or(5432, |p| p.default_port);
    let mut others = Vec::new();
    let mut cfg: tokio_postgres::Config = if endpoint.starts_with("postgres://") || endpoint.starts_with("postgresql://") {
        let (url, extra) = split_url_params(&endpoint, URL_KEYS);
        others = extra;
        // The parser takes 5432 for an absent port.
        let mut start = url.find("://").map_or(0, |i| i + 3);
        start += url[start..].find('@').map_or(0, |i| i + 1);
        let end = url[start..].find(['/', '?']).map_or(url.len(), |i| start + i);
        let host = &url[start..end];
        let url = if port != 5432 && !host.is_empty() && !host.contains(',') && parse_host_endpoint(host).port.is_none() {
            format!("{}:{port}{}", &url[..end], &url[end..])
        } else {
            url
        };
        url.parse().context("invalid PostgreSQL connection string")?
    } else if endpoint.contains('=') {
        let (text, extra) = split_keywords(&endpoint);
        others = extra;
        let mut cfg: tokio_postgres::Config = text.parse().context("invalid PostgreSQL connection string")?;
        if cfg.get_ports().is_empty() {
            cfg.port(port);
        }
        cfg
    } else {
        let e = parse_host_endpoint(&endpoint);
        let mut cfg = tokio_postgres::Config::new();
        let database = c.product().map_or("postgres", |p| p.database);
        cfg.host(&e.host).port(e.port.unwrap_or(port)).dbname(e.database.as_deref().unwrap_or(database));
        cfg
    };
    let other = |key: &str| others.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    if !c.user.is_empty() {
        cfg.user(&c.user);
    }
    if let Some(pw) = p.password.as_deref().filter(|p| !p.is_empty()) {
        cfg.password(pw);
    }
    cfg.application_name("omni-sql");
    cfg.connect_timeout(Duration::from_secs(15));
    // sslmode as libpq has it, or ssl=true as other clients do.
    let given = |key: &str| others.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.to_ascii_lowercase());
    let url_mode = match given("sslmode") {
        Some(m) if matches!(m.as_str(), "disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full") => Some(m),
        Some(m) if m == "no-verify" => Some("require".into()),
        Some(m) => bail!("unknown sslmode in the connection string: {m}"),
        None => ["ssl", "requiressl"].iter().any(|k| given(k).is_some_and(|v| matches!(v.as_str(), "true" | "1" | "on" | "yes"))).then(|| "require".into()),
    };
    let (mode, verify) = tls_policy(c, url_mode.as_deref());
    cfg.ssl_mode(mode);
    // "system" is libpq's name for the system's authorities, always used here.
    let root_cert = c.option_str("sslrootcert").or(other("sslrootcert")).filter(|p| *p != "system").map(str::to_string);
    // Supabase's shared pooler in transaction mode. The pgbouncer flag is
    // what Prisma URLs carry for the same case.
    let supavisor = cfg.get_ports().contains(&6543) && cfg.get_hosts().iter().any(|h| matches!(h, Host::Tcp(h) if h.ends_with(".pooler.supabase.com")));
    let pooled = supavisor || other("pgbouncer") == Some("true");
    Ok(Settings { cfg, verify, root_cert, pooled })
}

fn tls(verify: bool, root_cert: Option<&str>) -> Result<MakeTlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();
    builder.danger_accept_invalid_certs(!verify).danger_accept_invalid_hostnames(!verify);
    if let Some(path) = root_cert {
        let pem = std::fs::read(path).with_context(|| format!("cannot read the certificate file {path}"))?;
        builder.add_root_certificate(native_tls::Certificate::from_pem(&pem).with_context(|| format!("invalid certificate file {path}"))?);
    }
    Ok(MakeTlsConnector::new(builder.build()?))
}

#[async_trait]
impl Driver for PostgresDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let s = build_config(p)?;
        let connector = tls(s.verify, s.root_cert.as_deref())?;
        let (client, conn, server) = match tokio::time::timeout(CONNECT_TIMEOUT, open(&s.cfg, &connector)).await {
            Ok(r) => r.map_err(|e| connect_error(e, &s))?,
            Err(_) => bail!("the server did not answer within {} s", CONNECT_TIMEOUT.as_secs()),
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });
        // A pooler would leave the setting on a connection others use.
        if !s.pooled {
            // Show timestamps in the user's time zone, as psql would.
            let _ = client.batch_execute("SET DateStyle = 'ISO'").await;
        }
        let read_only = p.config.option_bool("readOnly").unwrap_or(false);
        let mut c = PgConnection { client, connector, server, flavor: Flavor::Postgres, version: 0, pooled: s.pooled, read_only, open_transaction: false };
        // Servers with a partial catalog stay plain PostgreSQL.
        if let Ok(rows) = c.rows("SELECT version()::text, current_setting('server_version_num')::text", &[]).await
            && let Some(row) = rows.first()
        {
            let version: Option<String> = row.get(0);
            c.flavor = flavor_of(&version.unwrap_or_default());
            c.version = row.get::<_, Option<String>>(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        }
        Ok(Box::new(c))
    }
}

/// Databases whose catalog or SQL differs from PostgreSQL's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Postgres,
    Cockroach,
    Yugabyte,
}

fn flavor_of(version: &str) -> Flavor {
    if version.contains("CockroachDB") {
        Flavor::Cockroach
    } else if version.contains("-YB-") {
        Flavor::Yugabyte
    } else {
        Flavor::Postgres
    }
}

/// The addresses of a server with a single host name. A session opened on one
/// of them can send its cancel to the same place.
async fn addresses(cfg: &tokio_postgres::Config) -> Option<(String, Vec<SocketAddr>)> {
    let ([Host::Tcp(host)], [], ports) = (cfg.get_hosts(), cfg.get_hostaddrs(), cfg.get_ports()) else { return None };
    let port = match ports {
        [] => 5432,
        [port] => *port,
        _ => return None,
    };
    let found: Vec<_> = tokio::net::lookup_host((host.as_str(), port)).await.ok()?.collect();
    let plain = |a: &SocketAddr| !matches!(a, SocketAddr::V6(a) if a.scope_id() != 0);
    (!found.is_empty() && found.iter().all(plain)).then(|| (host.clone(), found))
}

type PgWorker = tokio_postgres::Connection<tokio_postgres::Socket, postgres_native_tls::TlsStream<tokio_postgres::Socket>>;

/// Connects, and says the host name and address it reached when known.
async fn open(cfg: &tokio_postgres::Config, connector: &MakeTlsConnector) -> Result<(tokio_postgres::Client, PgWorker, Option<(String, SocketAddr)>), tokio_postgres::Error> {
    let mut failed = None;
    if let Some((host, addresses)) = addresses(cfg).await {
        for address in addresses {
            match cfg.clone().hostaddr(address.ip()).connect(connector.clone()).await {
                Ok((client, worker)) => return Ok((client, worker, Some((host, address)))),
                Err(e) => failed = Some(e),
            }
        }
    }
    match failed {
        Some(e) => Err(e),
        None => cfg.connect(connector.clone()).await.map(|(client, worker)| (client, worker, None)),
    }
}

/// The connection that carries a cancel, still readable after the request is
/// sent and its TLS session is gone.
#[derive(Clone)]
struct Shared(Arc<Mutex<TcpStream>>);

impl AsyncRead for Shared {
    fn poll_read(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_read(cx, buf)
    }
}

impl AsyncWrite for Shared {
    fn poll_write(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_flush(cx)
    }
    /// Left to the server, which closes once it has acted.
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Asks the server to stop the running statement and waits for it to act: it
/// signals the statement before closing the connection, so the cancel cannot
/// reach the next statement (libpq waits the same way).
async fn send_cancel(token: tokio_postgres::CancelToken, mut connector: MakeTlsConnector, server: Option<(String, SocketAddr)>) -> Result<()> {
    let Some((host, address)) = server else { return Ok(token.cancel_query(connector).await?) };
    let mut socket = Shared(Arc::new(Mutex::new(TcpStream::connect(address).await?)));
    let tls = MakeTlsConnect::<Shared>::make_tls_connect(&mut connector, &host)?;
    token.cancel_query_raw(socket.clone(), tls).await?;
    // Closed, or reset by a server that did not read everything.
    while socket.read(&mut [0; 256]).await.is_ok_and(|n| n > 0) {}
    Ok(())
}

/// A failed connect, with what the user can do about the usual causes.
fn connect_error(e: tokio_postgres::Error, s: &Settings) -> anyhow::Error {
    let refused = e.as_db_error().is_some_and(|d| d.code().code() == "28P01" || d.code().code() == "28000" && !d.message().contains("pg_hba.conf"));
    let text = format!("{:#}", describe(e));
    if text.contains("password missing") {
        return anyhow::anyhow!("authentication failed: the server asks for a password");
    }
    if refused && !text.contains("authentication failed") {
        return anyhow::anyhow!("authentication failed: {text}");
    }
    if s.verify && text.contains("TLS handshake") {
        return anyhow::anyhow!("{text}\nHINT: a server with its own certificate authority needs its CA file (sslrootcert) in the connection URL, or its certificate trusted in the connection's options");
    }
    let direct_supabase = s.cfg.get_hosts().iter().any(|h| matches!(h, Host::Tcp(h) if h.starts_with("db.") && h.ends_with(".supabase.co")));
    if direct_supabase && text.contains("connect") {
        return anyhow::anyhow!("{text}\nHINT: this Supabase address answers only over IPv6; on an IPv4 network use the session pooler's host");
    }
    anyhow::anyhow!(text)
}

/// tokio-postgres hides the server message behind "db error"; surface it.
fn describe(e: tokio_postgres::Error) -> anyhow::Error {
    if let Some(db) = e.as_db_error() {
        let mut msg = format!("{}: {}", db.severity(), db.message());
        if let Some(detail) = db.detail() {
            msg.push_str(&format!("\nDETAIL: {detail}"));
        }
        if let Some(hint) = db.hint() {
            msg.push_str(&format!("\nHINT: {hint}"));
        } else if db.code().code() == "40001" {
            msg.push_str("\nHINT: the transaction conflicted with another one; run it again");
        }
        if let Some(tokio_postgres::error::ErrorPosition::Original(pos)) = db.position() {
            msg.push_str(&format!("\nPOSITION: {pos}"));
        }
        return anyhow::anyhow!("{msg} (SQLSTATE {})", db.code().code());
    }
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(&format!(": {s}"));
        src = s.source();
    }
    anyhow::anyhow!(msg)
}

pub struct PgConnection {
    client: tokio_postgres::Client,
    connector: MakeTlsConnector,
    /// The host name and address of the session, where its cancels go.
    server: Option<(String, SocketAddr)>,
    flavor: Flavor,
    /// `server_version_num`; 0 when unknown.
    version: i32,
    pooled: bool,
    read_only: bool,
    /// A read-only transaction was opened and its ROLLBACK not confirmed.
    open_transaction: bool,
}

// ───────── SQL text

/// How a server reads quotes; the rest of the syntax follows `mysql`.
#[derive(Clone, Copy)]
pub(crate) struct Syntax {
    pub mysql: bool,
    /// Backslash escapes in '…' and in "…".
    pub single_escapes: bool,
    pub double_escapes: bool,
}

const POSTGRES: Syntax = Syntax { mysql: false, single_escapes: false, double_escapes: false };

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    /// Unquoted word or number, in upper case.
    Word(String),
    /// "…" or `…`.
    Quoted(String),
    /// Any other character; a string literal is one `'`.
    Punct(char),
    /// A comment MySQL-like servers run as SQL (`/*! … */`).
    Executable,
}

/// The tokens of `sql` outside comments. Text left open by a quote ends there.
pub(crate) fn tokens(sql: &str, syntax: Syntax) -> Vec<Tok> {
    let c: Vec<char> = sql.chars().collect();
    let at = |i: usize| c.get(i).copied();
    let quoted = |mut i: usize, close: char, escapes: bool| {
        let mut text = String::new();
        while let Some(ch) = at(i) {
            if escapes && ch == '\\' {
                text.extend(at(i + 1));
                i += 2;
            } else if ch == close && at(i + 1) != Some(close) {
                return (text, i + 1);
            } else {
                text.push(ch);
                i += if ch == close { 2 } else { 1 };
            }
        }
        (text, c.len())
    };
    let in_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' || !ch.is_ascii();
    let mut out = Vec::new();
    // Whether the last string was an E'': one that continues it is too.
    let mut escaped = false;
    let mut i = 0;
    while let Some(ch) = at(i) {
        let next = at(i + 1);
        let dashes = ch == '-' && next == Some('-') && (!syntax.mysql || at(i + 2).is_none_or(|x| x <= ' '));
        if ch <= ' ' {
            i += 1;
        } else if dashes || syntax.mysql && ch == '#' {
            while at(i).is_some_and(|x| x != '\n' && (syntax.mysql || x != '\r')) {
                i += 1;
            }
        } else if ch == '/' && next == Some('*') {
            if syntax.mysql && (at(i + 2) == Some('!') || matches!(at(i + 2), Some('M' | 'T')) && at(i + 3) == Some('!')) {
                out.push(Tok::Executable);
            }
            let mut depth = 1;
            i += 2;
            while depth > 0 && i < c.len() {
                match (at(i), at(i + 1)) {
                    (Some('*'), Some('/')) => (depth, i) = (depth - 1, i + 2),
                    (Some('/'), Some('*')) if !syntax.mysql => (depth, i) = (depth + 1, i + 2),
                    _ => i += 1,
                }
            }
        } else if ch == '\'' {
            let e_string = !syntax.mysql && i > 0 && matches!(c[i - 1], 'e' | 'E') && matches!(out.last(), Some(Tok::Word(w)) if w == "E");
            let e_string = e_string || escaped && out.last() == Some(&Tok::Punct('\''));
            escaped = e_string;
            i = quoted(i + 1, '\'', syntax.single_escapes || e_string).1;
            out.push(Tok::Punct('\''));
        } else if ch == '"' || syntax.mysql && ch == '`' {
            let (name, end) = quoted(i + 1, ch, ch == '"' && syntax.double_escapes);
            i = end;
            out.push(Tok::Quoted(name));
        } else if ch == '$' && !syntax.mysql {
            let tag_end = (i + 1..c.len()).find(|j| !(in_word(c[*j]) && c[*j] != '$')).filter(|j| c[*j] == '$' && !next.is_some_and(|n| n.is_ascii_digit()));
            match tag_end {
                Some(end) => {
                    let tag = &c[i..=end];
                    let close = (end + 1..c.len()).find(|j| c[*j..].starts_with(tag));
                    i = close.map_or(c.len(), |j| j + tag.len());
                    escaped = false;
                    out.push(Tok::Punct('\''));
                }
                None => {
                    i += 1;
                    out.push(Tok::Punct('$'));
                }
            }
        } else if let Some(end) = number_end(&c, i, out.last() == Some(&Tok::Punct('.'))) {
            out.push(Tok::Word(c[i..end].iter().collect::<String>().to_uppercase()));
            i = end;
        } else if in_word(ch) {
            let end = (i..c.len()).find(|j| !in_word(c[*j])).unwrap_or(c.len());
            out.push(Tok::Word(c[i..end].iter().collect::<String>().to_uppercase()));
            i = end;
        } else {
            out.push(Tok::Punct(ch));
            i += 1;
        }
    }
    out
}

/// The end of a decimal number at `i`, when it ends there whatever follows:
/// in "1.5into" and "1e5into" MySQL reads INTO next. `None` for a word.
fn number_end(c: &[char], i: usize, fraction: bool) -> Option<usize> {
    let digits = |from: usize| (from..c.len()).find(|j| !c[*j].is_ascii_digit()).unwrap_or(c.len());
    let end = digits(i);
    if end == i {
        return None;
    }
    if matches!(c.get(end), Some('e' | 'E')) {
        let from = end + 1 + usize::from(matches!(c.get(end + 1), Some('+' | '-')));
        let exponent = digits(from.min(c.len()));
        if exponent > from {
            return Some(exponent);
        }
    }
    fraction.then_some(end)
}

/// How many statements the tokens hold.
pub(crate) fn statements(tokens: &[Tok]) -> usize {
    tokens.split(|t| *t == Tok::Punct(';')).filter(|s| !s.is_empty()).count()
}

/// The first word, past opening parentheses.
pub(crate) fn lead(tokens: &[Tok]) -> &str {
    match tokens.iter().find(|t| **t != Tok::Punct('(')) {
        Some(Tok::Word(w)) => w,
        _ => "",
    }
}

/// Functions (by prefix) whose effect a read-only transaction neither refuses
/// nor undoes: other connections, the server's files, processes and locks.
const UNSAFE_FUNCTIONS: &[&str] = &[
    "DBLINK", "LO_EXPORT", "PG_TERMINATE_BACKEND", "PG_CANCEL_BACKEND", "PG_RELOAD_CONF", "PG_ROTATE_LOGFILE", "PG_SWITCH_WAL", "PG_SWITCH_XLOG", "PG_PROMOTE",
    "PG_FILE_", "PG_CREATE_", "PG_DROP_REPLICATION", "PG_LOGICAL_", "PG_COPY_", "PG_REPLICATION_", "PG_WAL_REPLAY", "PG_ADVISORY_LOCK", "PG_TRY_ADVISORY_LOCK",
    "PG_STAT_RESET", "PG_STAT_STATEMENTS_RESET", "HTTP", "INVOKE", "QUERY_EXPORT_TO_S3", "PG_BACKUP_", "PG_START_BACKUP", "PG_STOP_BACKUP", "PG_LOG_", "QUERY_TO_XML", "CRDB_INTERNAL",
];

/// Text checks of a read-only connection. The server enforces the rest: the
/// statement runs in a read-only transaction that is always rolled back.
fn check_read_only(sql: &str, flavor: Flavor, pooled: bool) -> Result<()> {
    let t = tokens(sql, POSTGRES);
    if statements(&t) != 1 {
        bail!("read-only connection: run one statement at a time");
    }
    // The simple protocol used there would run what follows a semicolon.
    if pooled && sql.trim_end().trim_end_matches(';').contains(';') {
        bail!("read-only connection: a semicolon inside the statement is not accepted through a transaction pooler");
    }
    let first = lead(&t);
    if !matches!(first, "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN") {
        bail!("read-only connection: {} is not allowed", if first.is_empty() { "this statement" } else { first });
    }
    for (i, tok) in t.iter().enumerate() {
        let (Tok::Word(name) | Tok::Quoted(name)) = tok else { continue };
        let upper = name.to_uppercase();
        let call = t.get(i + 1) == Some(&Tok::Punct('('));
        if call && UNSAFE_FUNCTIONS.iter().any(|f| upper.starts_with(f)) || flavor == Flavor::Cockroach && upper == "CRDB_INTERNAL" {
            bail!("read-only connection: {name} is not allowed");
        }
        // U&"…" can spell any name with escapes.
        if upper == "U" && t.get(i + 1) == Some(&Tok::Punct('&')) && matches!(t.get(i + 2), Some(Tok::Quoted(_))) {
            bail!("read-only connection: U&\"\" identifiers are not allowed");
        }
        if flavor == Flavor::Cockroach && matches!(tok, Tok::Word(_)) && matches!(upper.as_str(), "INSERT" | "UPSERT" | "UPDATE" | "DELETE" | "INTO") {
            bail!("read-only connection: {upper} is not allowed");
        }
    }
    Ok(())
}

// ───────── value decoding

/// Accepts every type and turns it into a displayable/storable value.
struct AnyVal(Val);

/// A `json` value as the server wrote it.
struct JsonText(String);

impl<'a> FromSql<'a> for JsonText {
    fn from_sql(_: &Type, raw: &'a [u8]) -> std::result::Result<Self, BoxErr> {
        Ok(Self(std::str::from_utf8(raw)?.to_string()))
    }
    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::JSON | Type::TEXT)
    }
}

impl<'a> FromSql<'a> for AnyVal {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, BoxErr> {
        // Bytes this code cannot read are shown as they are, not as NULL.
        Ok(AnyVal(decode(ty, raw).unwrap_or_else(|_| Val::Bytes(raw.to_vec()))))
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, BoxErr> {
        Ok(AnyVal(Val::Null))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

impl From<Val> for omni_core::CellValue {
    fn from(v: Val) -> Self {
        match v {
            Val::Null => CellValue::Null,
            Val::Bool(b) => CellValue::Bool(b),
            Val::Int(i) => CellValue::Int(i),
            Val::Float(f) => CellValue::Float(f),
            Val::Text(s) => CellValue::Text(s),
            Val::Bytes(b) => CellValue::Bytes(b),
        }
    }
}

type BoxErr = Box<dyn StdError + Sync + Send>;
type Decoded<T> = std::result::Result<T, BoxErr>;

/// Reads a binary value from the start; short data is an error.
struct Bin<'a>(&'a [u8]);

macro_rules! bin_numbers {
    ($($name:ident),+) => { $(fn $name(&mut self) -> Decoded<$name> {
        Ok($name::from_be_bytes(self.take(size_of::<$name>())?.try_into()?))
    })+ };
}

impl<'a> Bin<'a> {
    fn take(&mut self, n: usize) -> Decoded<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or("short value")?;
        self.0 = tail;
        Ok(head)
    }

    bin_numbers!(u8, u16, i32, u32, i64, u64, f32, f64);

    /// A value after its length; `None` for NULL.
    fn field(&mut self) -> Decoded<Option<&'a [u8]>> {
        match self.i32()? {
            n if n < 0 => Ok(None),
            n => self.take(n as usize).map(Some),
        }
    }

    fn cstr(&mut self) -> Decoded<&'a str> {
        let end = self.0.iter().position(|b| *b == 0).ok_or("open string")?;
        let text = std::str::from_utf8(self.take(end)?)?;
        self.take(1)?;
        Ok(text)
    }

    fn point(&mut self) -> Decoded<String> {
        Ok(format!("({},{})", self.f64()?, self.f64()?))
    }
}

fn decode(ty: &Type, raw: &[u8]) -> Decoded<Val> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
    let mut b = Bin(raw);
    let infinite = |low: bool| Val::Text(if low { "-infinity" } else { "infinity" }.into());
    Ok(match *ty {
        Type::BOOL => Val::Bool(bool::from_sql(ty, raw)?),
        Type::INT2 => Val::Int(i16::from_sql(ty, raw)? as i64),
        Type::INT4 => Val::Int(i32::from_sql(ty, raw)? as i64),
        Type::INT8 => Val::Int(i64::from_sql(ty, raw)?),
        Type::OID | Type::XID | Type::CID | Type::REGCLASS | Type::REGTYPE | Type::REGPROC | Type::REGPROCEDURE | Type::REGNAMESPACE | Type::REGROLE
        | Type::REGOPER | Type::REGOPERATOR | Type::REGCONFIG | Type::REGDICTIONARY | Type::REGCOLLATION => Val::Int(b.u32()? as i64),
        Type::XID8 => Val::Text(b.u64()?.to_string()),
        Type::FLOAT4 => Val::Float(f32::from_sql(ty, raw)? as f64),
        Type::FLOAT8 => Val::Float(f64::from_sql(ty, raw)?),
        Type::NUMERIC => Val::Text(numeric_to_string(raw)?),
        Type::BYTEA => Val::Bytes(raw.to_vec()),
        Type::TIMESTAMP | Type::TIMESTAMPTZ if matches!(raw, [0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]) => infinite(false),
        Type::TIMESTAMP | Type::TIMESTAMPTZ if matches!(raw, [0x80, 0, 0, 0, 0, 0, 0, 0]) => infinite(true),
        Type::DATE if matches!(raw, [0x7f, 0xff, 0xff, 0xff]) => infinite(false),
        Type::DATE if matches!(raw, [0x80, 0, 0, 0]) => infinite(true),
        Type::TIMESTAMP => Val::Text(NaiveDateTime::from_sql(ty, raw)?.format("%Y-%m-%d %H:%M:%S%.f").to_string()),
        Type::TIMESTAMPTZ => {
            let t = DateTime::<Utc>::from_sql(ty, raw)?.with_timezone(&chrono::Local);
            Val::Text(t.format("%Y-%m-%d %H:%M:%S%.f%:z").to_string())
        }
        Type::DATE => Val::Text(NaiveDate::from_sql(ty, raw)?.to_string()),
        Type::TIME if Bin(raw).i64()? == 86_400_000_000 => Val::Text("24:00:00".into()),
        Type::TIME => Val::Text(NaiveTime::from_sql(ty, raw)?.to_string()),
        Type::TIMETZ => {
            let time = clock(b.i64()?);
            // Seconds west of UTC.
            let zone = b.i32()?;
            let (sign, z) = (if zone > 0 { '-' } else { '+' }, zone.unsigned_abs());
            let seconds = if z % 60 == 0 { String::new() } else { format!(":{:02}", z % 60) };
            Val::Text(format!("{time}{sign}{:02}:{:02}{seconds}", z / 3600, z / 60 % 60))
        }
        Type::UUID => Val::Text(uuid::Uuid::from_sql(ty, raw)?.to_string()),
        Type::JSON | Type::JSONB => Val::Text(serde_json::Value::from_sql(ty, raw)?.to_string()),
        Type::INTERVAL => Val::Text(interval_to_string(raw)?),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN | Type::XML | Type::CSTRING | Type::REFCURSOR => {
            Val::Text(std::str::from_utf8(raw)?.to_string())
        }
        // "char": one byte, zero for the empty value.
        Type::CHAR => Val::Text(match b.u8()? {
            0 => String::new(),
            c if c.is_ascii() => (c as char).to_string(),
            c => format!("\\{c:03o}"),
        }),
        Type::INET | Type::CIDR => Val::Text(inet_to_string(b)?),
        Type::MACADDR | Type::MACADDR8 => Val::Text(raw.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":")),
        Type::BIT | Type::VARBIT => {
            let bits = usize::try_from(b.i32()?)?;
            if bits > b.0.len() * 8 {
                return Err("short bit string".into());
            }
            Val::Text((0..bits).map(|i| if (b.0[i / 8] >> (7 - i % 8)) & 1 == 1 { '1' } else { '0' }).collect())
        }
        // Cents, as in almost every lc_monetary; the wire does not say.
        Type::MONEY => {
            let n = b.i64()?;
            Val::Text(format!("{}{}.{:02}", if n < 0 { "-" } else { "" }, n.unsigned_abs() / 100, n.unsigned_abs() % 100))
        }
        Type::PG_LSN => Val::Text(format!("{:X}/{:X}", b.u32()?, b.u32()?)),
        Type::TID => Val::Text(format!("({},{})", b.u32()?, b.u16()?)),
        Type::POINT => Val::Text(b.point()?),
        Type::LSEG => Val::Text(format!("[{},{}]", b.point()?, b.point()?)),
        Type::BOX => Val::Text(format!("{},{}", b.point()?, b.point()?)),
        Type::LINE => Val::Text(format!("{{{},{},{}}}", b.f64()?, b.f64()?, b.f64()?)),
        Type::CIRCLE => Val::Text(format!("<{},{}>", b.point()?, b.f64()?)),
        Type::PATH | Type::POLYGON => {
            let closed = *ty == Type::POLYGON || b.u8()? != 0;
            let points = (0..b.i32()?).map(|_| b.point()).collect::<Decoded<Vec<_>>>()?.join(",");
            Val::Text(if closed { format!("({points})") } else { format!("[{points}]") })
        }
        Type::TS_VECTOR => Val::Text(tsvector_to_string(b)?),
        Type::TSQUERY => {
            let text = if b.i32()? == 0 { String::new() } else { tsquery_to_string(&mut b, 0)?.0 };
            Val::Text(text)
        }
        Type::JSONPATH => Val::Text(versioned_text(raw)?),
        _ => match ty.kind() {
            PgKind::Array(item) => Val::Text(array_to_string(item, b)?),
            PgKind::Domain(base) => decode(base, raw)?,
            PgKind::Enum(_) => Val::Text(std::str::from_utf8(raw)?.to_string()),
            PgKind::Range(item) => Val::Text(range_to_string(item, b)?),
            PgKind::Multirange(item) => {
                let ranges = (0..b.i32()?).map(|_| range_to_string(item, Bin(b.field()?.ok_or("null range")?))).collect::<Decoded<Vec<_>>>()?;
                Val::Text(format!("{{{}}}", ranges.join(",")))
            }
            PgKind::Composite(_) => Val::Text(record_to_string(ty, b)?),
            _ if *ty == Type::RECORD => Val::Text(record_to_string(ty, b)?),
            // Extension types: their OID changes per database.
            _ => match ty.name() {
                "vector" => {
                    let n = b.u16()?;
                    b.u16()?;
                    Val::Text(bracketed((0..n).map(|_| b.f32()).collect::<Decoded<Vec<_>>>()?))
                }
                "halfvec" => {
                    let n = b.u16()?;
                    b.u16()?;
                    Val::Text(bracketed((0..n).map(|_| b.u16().map(half_to_f32)).collect::<Decoded<Vec<_>>>()?))
                }
                "sparsevec" => {
                    let (dims, n) = (b.i32()?, b.i32()?);
                    b.i32()?;
                    // Indices start at 0 on the wire and at 1 in SQL.
                    let at = (0..n).map(|_| b.i32()).collect::<Decoded<Vec<_>>>()?;
                    let items = at.into_iter().map(|i| Ok(format!("{}:{}", i as i64 + 1, b.f32()?))).collect::<Decoded<Vec<_>>>()?;
                    Val::Text(format!("{{{}}}/{dims}", items.join(",")))
                }
                "citext" => Val::Text(std::str::from_utf8(raw)?.to_string()),
                "ltree" | "lquery" | "ltxtquery" => Val::Text(versioned_text(raw)?),
                "hstore" => {
                    let quote = |s: &[u8]| Ok::<_, BoxErr>(format!("\"{}\"", std::str::from_utf8(s)?.replace('\\', "\\\\").replace('"', "\\\"")));
                    let mut pairs = Vec::new();
                    for _ in 0..b.i32()? {
                        let key = quote(b.field()?.ok_or("null key")?)?;
                        let value = b.field()?.map(quote).transpose()?;
                        pairs.push(format!("{key}=>{}", value.unwrap_or_else(|| "NULL".into())));
                    }
                    Val::Text(pairs.join(", "))
                }
                // EWKB in hexadecimal, as PostGIS prints it and reads it back.
                "geometry" | "geography" => Val::Text(raw.iter().map(|x| format!("{x:02X}")).collect()),
                _ => match std::str::from_utf8(raw) {
                    Ok(s) if !s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) => Val::Text(s.to_string()),
                    _ => Val::Bytes(raw.to_vec()),
                },
            },
        },
    })
}

fn bracketed(values: Vec<f32>) -> String {
    format!("[{}]", values.iter().map(f32::to_string).collect::<Vec<_>>().join(","))
}

fn half_to_f32(h: u16) -> f32 {
    let (exponent, fraction) = (((h >> 10) & 0x1f) as i32, (h & 0x3ff) as f32);
    let v = match exponent {
        0 => fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        e => (1.0 + fraction / 1024.0) * 2f32.powi(e - 15),
    };
    if h & 0x8000 != 0 { -v } else { v }
}

/// Text after a format version byte.
fn versioned_text(raw: &[u8]) -> Decoded<String> {
    match raw {
        [1, text @ ..] => Ok(std::str::from_utf8(text)?.to_string()),
        _ => Err("unknown format version".into()),
    }
}

/// `HH:MM:SS[.ffffff]` of microseconds since midnight.
fn clock(us: i64) -> String {
    let us = us.unsigned_abs();
    let mut t = format!("{:02}:{:02}:{:02}", us / 3_600_000_000, us / 60_000_000 % 60, us / 1_000_000 % 60);
    if !us.is_multiple_of(1_000_000) {
        t.push_str(format!(".{:06}", us % 1_000_000).trim_end_matches('0'));
    }
    t
}

fn inet_to_string(mut b: Bin) -> Decoded<String> {
    let (_family, bits, is_cidr, len) = (b.u8()?, b.u8()?, b.u8()? != 0, b.u8()?);
    let address: std::net::IpAddr = match len {
        4 => <[u8; 4]>::try_from(b.take(4)?)?.into(),
        16 => <[u8; 16]>::try_from(b.take(16)?)?.into(),
        _ => return Err("bad address".into()),
    };
    Ok(if is_cidr || bits != len * 8 { format!("{address}/{bits}") } else { address.to_string() })
}

fn tsvector_to_string(mut b: Bin) -> Decoded<String> {
    let mut words = Vec::new();
    for _ in 0..b.i32()? {
        let mut word = format!("'{}'", b.cstr()?.replace('\\', "\\\\").replace('\'', "''"));
        for i in 0..b.u16()? {
            let position = b.u16()?;
            let weight = ["", "C", "B", "A"][(position >> 14) as usize];
            word.push_str(&format!("{}{}{weight}", if i == 0 { ':' } else { ',' }, position & 0x3fff));
        }
        words.push(word);
    }
    Ok(words.join(" "))
}

/// One operand or operation of a tsquery and its priority. The wire has the
/// operator first, then its right side, then its left side.
fn tsquery_to_string(b: &mut Bin, depth: usize) -> Decoded<(String, u8)> {
    if depth > 500 {
        return Err("tsquery nested too deep".into());
    }
    if b.u8()? == 1 {
        let (weights, prefix) = (b.u8()?, b.u8()? != 0);
        let mut text = format!("'{}'", b.cstr()?.replace('\\', "\\\\").replace('\'', "''"));
        if weights != 0 || prefix {
            text.push(':');
            text.push_str(if prefix { "*" } else { "" });
            text.extend([(8, 'A'), (4, 'B'), (2, 'C'), (1, 'D')].iter().filter(|(bit, _)| weights & bit != 0).map(|(_, c)| *c));
        }
        return Ok((text, 5));
    }
    let wrap = |(text, inner): (String, u8), outer: u8| if inner < outer { format!("( {text} )") } else { text };
    let (sign, priority) = match b.u8()? {
        1 => {
            let operand = tsquery_to_string(b, depth + 1)?;
            return Ok((format!("!{}", wrap(operand, 4)), 4));
        }
        2 => ("&".to_string(), 2),
        3 => ("|".to_string(), 1),
        4 => match b.u16()? {
            1 => ("<->".to_string(), 3),
            n => (format!("<{n}>"), 3),
        },
        _ => return Err("unknown tsquery operator".into()),
    };
    let right = tsquery_to_string(b, depth + 1)?;
    let left = tsquery_to_string(b, depth + 1)?;
    // Phrases group from the left: one on the right keeps its parentheses.
    let right = wrap(right, if priority == 3 { 4 } else { priority });
    Ok((format!("{} {sign} {right}", wrap(left, priority)), priority))
}

/// The text of a value inside an array, range or composite.
fn item_text(ty: &Type, raw: &[u8]) -> Decoded<String> {
    Ok(match decode(ty, raw)? {
        Val::Bytes(b) => format!("\\x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
        v => omni_core::CellValue::from(v).to_display(),
    })
}

fn array_to_string(item: &Type, mut b: Bin) -> Decoded<String> {
    let dims = b.i32()?;
    b.i32()?;
    b.u32()?;
    if !(0..=6).contains(&dims) {
        return Err("bad array".into());
    }
    let mut lengths = Vec::new();
    for _ in 0..dims {
        lengths.push(b.i32()?);
        b.i32()?;
    }
    if lengths.is_empty() || lengths.iter().any(|n| *n <= 0) {
        return Ok("{}".into());
    }
    fn level(item: &Type, lengths: &[i32], b: &mut Bin) -> Decoded<String> {
        let mut parts = Vec::new();
        for _ in 0..lengths[0] {
            parts.push(if lengths.len() > 1 {
                level(item, &lengths[1..], b)?
            } else {
                match b.field()? {
                    None => "NULL".to_string(),
                    Some(raw) => {
                        let s = item_text(item, raw)?;
                        let quote = s.is_empty() || s.eq_ignore_ascii_case("null") || s.contains([',', '"', '{', '}', '\\']) || s.contains(char::is_whitespace);
                        if quote { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) } else { s }
                    }
                }
            });
        }
        Ok(format!("{{{}}}", parts.join(",")))
    }
    level(item, &lengths, &mut b)
}

/// Quoting shared by range bounds and composite fields.
fn quote_field(s: String) -> String {
    if s.is_empty() || s.contains(['(', ')', '[', ']', ',', '"', '\\']) || s.contains(char::is_whitespace) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\"\""))
    } else {
        s
    }
}

fn range_to_string(item: &Type, mut b: Bin) -> Decoded<String> {
    let flags = b.u8()?;
    let has = |bit: u8| flags & bit != 0;
    if has(0x01) {
        return Ok("empty".into());
    }
    let mut bound = |infinite: bool| -> Decoded<String> {
        if infinite {
            return Ok(String::new());
        }
        Ok(quote_field(item_text(item, b.field()?.ok_or("null bound")?)?))
    };
    let (low, high) = (bound(has(0x08))?, bound(has(0x10))?);
    Ok(format!("{}{low},{high}{}", if has(0x02) { '[' } else { '(' }, if has(0x04) { ']' } else { ')' }))
}

fn record_to_string(ty: &Type, mut b: Bin) -> Decoded<String> {
    let fields = if let PgKind::Composite(fields) = ty.kind() { fields.as_slice() } else { &[] };
    let mut parts = Vec::new();
    for i in 0..b.i32()? {
        let oid = b.u32()?;
        let known = fields.get(i as usize).map(|f| f.type_().clone()).filter(|t| t.oid() == oid).or_else(|| Type::from_oid(oid));
        parts.push(match b.field()? {
            None => String::new(),
            Some(raw) => quote_field(match known {
                Some(t) => item_text(&t, raw)?,
                None => std::str::from_utf8(raw)?.to_string(),
            }),
        });
    }
    Ok(format!("({})", parts.join(",")))
}

fn be_i16(b: &[u8], at: usize) -> Decoded<i16> {
    Ok(i16::from_be_bytes(b.get(at..at + 2).ok_or("short numeric")?.try_into()?))
}

/// Exact text of a binary NUMERIC (base-10000 digits), any precision.
fn numeric_to_string(raw: &[u8]) -> Decoded<String> {
    let ndigits = be_i16(raw, 0)? as usize;
    let weight = be_i16(raw, 2)? as i32;
    let sign = be_i16(raw, 4)? as u16;
    let dscale = be_i16(raw, 6)? as usize;
    match sign {
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()),
        0xF000 => return Ok("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<i16> = (0..ndigits).map(|i| be_i16(raw, 8 + i * 2)).collect::<std::result::Result<_, _>>()?;
    let mut int_part = String::new();
    for i in 0..=weight.max(-1) {
        let d = digits.get(i as usize).copied().unwrap_or(0);
        if int_part.is_empty() {
            if d != 0 || i == weight {
                int_part = d.to_string();
            }
        } else {
            int_part.push_str(&format!("{d:04}"));
        }
    }
    if int_part.is_empty() {
        int_part.push('0');
    }
    let mut frac = String::new();
    let mut i = weight + 1;
    while frac.len() < dscale {
        let d = if i < 0 { 0 } else { digits.get(i as usize).copied().unwrap_or(0) };
        frac.push_str(&format!("{d:04}"));
        i += 1;
    }
    frac.truncate(dscale);
    let neg = if sign == 0x4000 { "-" } else { "" };
    Ok(if dscale > 0 { format!("{neg}{int_part}.{frac}") } else { format!("{neg}{int_part}") })
}

fn interval_to_string(raw: &[u8]) -> Decoded<String> {
    if raw.len() != 16 {
        return Err("bad interval".into());
    }
    let micros = i64::from_be_bytes(raw[0..8].try_into()?);
    let days = i32::from_be_bytes(raw[8..12].try_into()?);
    let months = i32::from_be_bytes(raw[12..16].try_into()?);
    let mut parts = Vec::new();
    let (y, m) = (months / 12, months % 12);
    if y != 0 {
        parts.push(format!("{y} year{}", if y.abs() == 1 { "" } else { "s" }));
    }
    if m != 0 {
        parts.push(format!("{m} mon{}", if m.abs() == 1 { "" } else { "s" }));
    }
    if days != 0 {
        parts.push(format!("{days} day{}", if days.abs() == 1 { "" } else { "s" }));
    }
    if micros != 0 || parts.is_empty() {
        let sign = if micros < 0 { "-" } else { "" };
        let us = micros.unsigned_abs();
        let (h, rem) = (us / 3_600_000_000, us % 3_600_000_000);
        let (mi, rem) = (rem / 60_000_000, rem % 60_000_000);
        let (s, frac) = (rem / 1_000_000, rem % 1_000_000);
        let mut t = format!("{sign}{h:02}:{mi:02}:{s:02}");
        if frac != 0 {
            t.push_str(format!(".{frac:06}").trim_end_matches('0'));
        }
        parts.push(t);
    }
    Ok(parts.join(" "))
}

fn kind_of(ty: &Type) -> Kind {
    match *ty {
        Type::BOOL => Kind::Bool,
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID | Type::XID | Type::CID | Type::REGCLASS | Type::REGTYPE | Type::REGPROC | Type::REGPROCEDURE
        | Type::REGNAMESPACE | Type::REGROLE | Type::REGOPER | Type::REGOPERATOR | Type::REGCONFIG | Type::REGDICTIONARY | Type::REGCOLLATION => Kind::Int,
        Type::FLOAT4 | Type::FLOAT8 => Kind::Float,
        Type::BYTEA => Kind::Bytes,
        _ => match ty.kind() {
            PgKind::Domain(base) => kind_of(base),
            _ => Kind::Text,
        },
    }
}

// ───────── catalog text

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn qi(s: &str) -> String {
    Dialect::Postgres.quote_ident(s)
}

/// CockroachDB's `SHOW CREATE TABLE` without its foreign keys (one constraint
/// per line), and how many it had.
fn without_foreign_keys(create: &str) -> (String, usize) {
    let mut lines: Vec<String> = Vec::new();
    let mut removed = 0;
    for line in create.lines() {
        if line.trim_start().starts_with("CONSTRAINT ") && line.contains(" FOREIGN KEY (") {
            removed += 1;
            continue;
        }
        // The last item before the closing parenthesis has no comma.
        if removed > 0 && line.starts_with(')')
            && let Some(last) = lines.last_mut()
            && last.ends_with(',')
        {
            last.pop();
        }
        lines.push(line.to_string());
    }
    (lines.join("\n"), removed)
}

/// YugabyteDB's primary key columns with the order each one is stored in
/// (`pg_index.indoption`), which decides how the table is sharded.
fn yugabyte_key(columns: &[(String, i32)]) -> String {
    let (hash, range): (Vec<_>, Vec<_>) = columns.iter().partition(|(_, option)| option & 4 != 0);
    let names = hash.iter().map(|(c, _)| qi(c)).collect::<Vec<_>>().join(", ");
    let mut parts = match hash.len() {
        0 => vec![],
        1 => vec![format!("{names} HASH")],
        _ => vec![format!("({names}) HASH")],
    };
    parts.extend(range.iter().map(|(c, option)| format!("{} {}", qi(c), if option & 1 != 0 { "DESC" } else { "ASC" })));
    parts.join(", ")
}

/// TimescaleDB's own schemas, not the user's: catalog, chunks and API.
fn is_timescale_schema(name: &str) -> bool {
    name.starts_with("_timescaledb_") || matches!(name, "timescaledb_information" | "timescaledb_experimental" | "toolkit_experimental")
}

#[async_trait]
impl Connection for PgConnection {
    async fn ping(&mut self) -> Result<()> {
        self.client.simple_query("SELECT 1").await.map_err(describe)?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if !self.read_only {
            return self.stream(sql, out, cancel).await;
        }
        check_read_only(sql, self.flavor, self.pooled)?;
        if self.open_transaction {
            self.client.batch_execute("ROLLBACK").await.map_err(describe)?;
        }
        self.open_transaction = true;
        self.client.batch_execute("BEGIN TRANSACTION READ ONLY").await.map_err(describe)?;
        let result = self.stream(sql, out, cancel).await;
        // Queued even when it cannot finish in time (a cancel the server is slow to honor).
        if let Ok(Ok(())) = tokio::time::timeout(Duration::from_millis(400), self.client.batch_execute("ROLLBACK")).await {
            self.open_transaction = false;
        }
        result
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self
            .rows(
                "SELECT nspname FROM pg_namespace
                 WHERE nspname NOT IN ('pg_catalog','information_schema','pg_toast') AND nspname NOT LIKE 'pg_temp_%'
                   AND nspname NOT LIKE 'pg_toast_temp_%' ORDER BY nspname",
                &[],
            )
            .await?;
        let mut names: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        if self.flavor == Flavor::Cockroach {
            names.retain(|n| n != "crdb_internal" && n != "pg_extension");
        }
        if self.timescale_schema().await.is_some() {
            names.retain(|n| !is_timescale_schema(n));
        }
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        // The rowid of a table without a primary key and shard columns.
        let hidden = if self.flavor == Flavor::Cockroach { "AND a.attishidden IS NOT TRUE" } else { "" };
        let cols = self
            .rows(
                &format!(
                    "SELECT n.nspname, c.relname, c.relkind::text, obj_description(c.oid, 'pg_class'),
                        a.attname, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
                        pg_get_expr(d.adbin, d.adrelid), col_description(c.oid, a.attnum)
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped {hidden}
                 LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
                 WHERE n.nspname = ANY($1) AND c.relkind IN ('r','v','m','p','f')
                 ORDER BY n.nspname, c.relname, a.attnum"
                ),
                &[(&schemas, Type::TEXT_ARRAY)],
            )
            .await?;
        let constraints = self.constraints(&schemas).await?;
        // Functions an extension brought are not the user's (CockroachDB has none).
        let extensions = if self.flavor == Flavor::Cockroach {
            ""
        } else {
            "AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = 'pg_proc'::regclass AND e.objid = p.oid AND e.deptype = 'e')"
        };
        let funcs = self
            .rows(
                &format!(
                    "SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid),
                        pg_get_function_result(p.oid), p.prokind::text
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE n.nspname = ANY($1) {extensions} ORDER BY n.nspname, p.proname"
                ),
                &[(&schemas, Type::TEXT_ARRAY)],
            )
            .await?;
        // Chunks of a hypertable can live in a user's schema.
        let mut chunks = std::collections::HashSet::new();
        if self.timescale_schema().await.is_some() {
            let rows = self
                .rows(
                    "SELECT chunk_schema::text, chunk_name::text FROM timescaledb_information.chunks WHERE chunk_schema::text = ANY($1)",
                    &[(&schemas, Type::TEXT_ARRAY)],
                )
                .await?;
            chunks.extend(rows.iter().map(|r| (r.get::<_, String>(0), r.get::<_, String>(1))));
        }

        let mut out: Vec<SchemaMeta> =
            schemas.iter().map(|s| SchemaMeta { name: s.clone(), relations: vec![], functions: vec![] }).collect();
        let idx = |out: &Vec<SchemaMeta>, s: &str| out.iter().position(|x| x.name == s);
        for r in &cols {
            let (schema, rel, kind, rdesc): (String, String, String, Option<String>) = (r.get(0), r.get(1), r.get(2), r.get(3));
            let Some(si) = idx(&out, &schema) else { continue };
            let table = (schema, rel);
            if chunks.contains(&table) {
                continue;
            }
            let rel = table.1;
            let rels = &mut out[si].relations;
            if rels.last().is_none_or(|l| l.name != rel) {
                rels.push(RelationMeta {
                    name: rel.clone(),
                    kind: if kind == "v" || kind == "m" { RelationKind::View } else { RelationKind::Table },
                    description: rdesc,
                    columns: vec![],
                    constraints: vec![],
                    stats: None,
                });
            }
            if let Some(name) = r.get::<_, Option<String>>(4) {
                rels.last_mut().unwrap().columns.push(ColumnMeta {
                    name,
                    data_type: r.get::<_, Option<String>>(5).unwrap_or_default(),
                    nullable: r.get::<_, Option<bool>>(6).unwrap_or(true),
                    is_primary_key: false,
                    default_value: r.get(7),
                    description: r.get(8),
                    foreign_key_to: None,
                    fields: vec![],
                });
            }
        }
        for c in constraints {
            let Some(si) = idx(&out, &c.schema) else { continue };
            let Some(relation) = out[si].relations.iter_mut().find(|x| x.name == c.table) else { continue };
            let kind = match c.kind.as_str() {
                "p" => ConstraintKind::Primary,
                "f" => ConstraintKind::Foreign,
                _ => ConstraintKind::Unique,
            };
            if kind == ConstraintKind::Primary {
                for col in relation.columns.iter_mut().filter(|x| c.columns.contains(&x.name)) {
                    col.is_primary_key = true;
                }
            }
            if kind == ConstraintKind::Foreign && c.columns.len() == 1
                && let (Some((schema, table)), Some(column)) = (c.target, c.target_columns.into_iter().next())
                && let Some(col) = relation.columns.iter_mut().find(|x| x.name == c.columns[0]) {
                    col.foreign_key_to = Some(ColumnRef { schema, table, column });
                }
            relation.constraints.push(ConstraintMeta { name: c.name, kind, columns: c.columns });
        }
        for r in &funcs {
            let schema: String = r.get(0);
            let Some(si) = idx(&out, &schema) else { continue };
            let kind: String = r.get(4);
            out[si].functions.push(FunctionMeta {
                name: r.get(1),
                signature: r.get::<_, Option<String>>(2).unwrap_or_default(),
                return_type: r.get(3),
                kind: if kind == "p" { FunctionKind::Procedure } else { FunctionKind::Function },
            });
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        if self.flavor == Flavor::Cockroach {
            let (s, t) = (q(schema), q(table));
            let rows = self
                .rows(
                    &format!(
                        "SELECT index_name::text, non_unique::bool,
                                CASE WHEN column_name LIKE 'crdb_internal_idx_expr%' THEN definition ELSE column_name END::text,
                                index_name::text IN (SELECT i.relname::text FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
                                    JOIN pg_class t ON t.oid = x.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace
                                    WHERE x.indisprimary AND n.nspname = {s} AND t.relname = {t})
                         FROM [SHOW INDEXES FROM {}.{}] WHERE NOT storing AND NOT implicit ORDER BY index_name, seq_in_index",
                        qi(schema),
                        qi(table)
                    ),
                    &[],
                )
                .await?;
            let mut out: Vec<IndexMeta> = Vec::new();
            for r in &rows {
                let (name, column) = (r.get::<_, String>(0), r.get::<_, Option<String>>(2).unwrap_or_default());
                match out.last_mut() {
                    Some(i) if i.name == name => i.columns.push(column),
                    _ => out.push(IndexMeta { name, unique: !r.get::<_, bool>(1), primary: r.get(3), columns: vec![column] }),
                }
            }
            return Ok(out);
        }
        let rows = self
            .rows(
                "SELECT i.relname, ix.indisunique, ix.indisprimary,
                        ARRAY(SELECT pg_get_indexdef(ix.indexrelid, k + 1, true) FROM generate_subscripts(ix.indkey, 1) k ORDER BY k)::text[]
                 FROM pg_index ix
                 JOIN pg_class t ON t.oid = ix.indrelid
                 JOIN pg_class i ON i.oid = ix.indexrelid
                 JOIN pg_namespace n ON n.oid = t.relnamespace
                 WHERE n.nspname = $1 AND t.relname = $2 ORDER BY i.relname",
                &[(&schema, Type::TEXT), (&table, Type::TEXT)],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| IndexMeta { name: r.get(0), unique: r.get(1), primary: r.get(2), columns: r.get(3) })
            .collect())
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}", qi(schema), qi(name));
        if self.flavor == Flavor::Cockroach {
            return self.show_create(kind, &target).await;
        }
        match kind {
            DefinitionKind::View => {
                if let Some(text) = self.continuous_aggregate(schema, name).await? {
                    return Ok(text);
                }
                let rows = self
                    .rows(&format!("SELECT c.relkind::text, pg_get_viewdef(c.oid, true) FROM pg_class c WHERE c.oid = {}::regclass", q(&target)), &[])
                    .await?;
                let row = rows.first().with_context(|| format!("view {target} not found"))?;
                let create = if row.get::<_, String>(0) == "m" { "CREATE MATERIALIZED VIEW" } else { "CREATE OR REPLACE VIEW" };
                Ok(format!("{create} {target} AS\n{}", row.get::<_, Option<String>>(1).unwrap_or_default()))
            }
            DefinitionKind::Function | DefinitionKind::Procedure => {
                let rows = self
                    .rows(
                        "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                         WHERE n.nspname = $1 AND p.proname = $2",
                        &[(&schema, Type::TEXT), (&name, Type::TEXT)],
                    )
                    .await?;
                Ok(rows.iter().map(|r| format!("{};", r.get::<_, String>(0).trim_end())).collect::<Vec<_>>().join("\n\n"))
            }
            DefinitionKind::Table => {
                let meta = self.introspect(&[schema.to_string()]).await?;
                let rel = meta
                    .into_iter()
                    .flat_map(|s| s.relations)
                    .find(|r| r.name == name)
                    .with_context(|| format!("table {target} not found"))?;
                self.create_table(schema, &rel, crate::ddl::create_table).await
            }
        }
    }

    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> Result<TableDump> {
        let target = format!("{}.{}", qi(schema), qi(&table.name));
        let oid = format!("{}::regclass", q(&target));
        let cockroach = self.flavor == Flavor::Cockroach;
        let mut dump = TableDump::default();
        // Foreign keys, checks and exclusions as the server writes them.
        let constraints = self
            .rows(
                &format!("SELECT conname::text, contype::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = {oid} AND contype IN ('f', 'c', 'x') ORDER BY contype, conname"),
                &[],
            )
            .await?;
        for r in &constraints {
            let (name, kind, definition): (String, String, String) = (r.get(0), r.get(1), r.get(2));
            if kind == "f" {
                dump.foreign_keys.push((name, definition));
            } else if !cockroach {
                dump.after.push(format!("ALTER TABLE {target} ADD CONSTRAINT {} {definition}", qi(&name)));
            }
        }
        if self.version >= 120_000 {
            let generated = self.rows(&format!("SELECT attname::text FROM pg_attribute WHERE attrelid = {oid} AND attnum > 0 AND attgenerated::text <> ''"), &[]).await?;
            dump.generated = generated.iter().map(|r| r.get(0)).collect();
        }
        if cockroach {
            // Its own text has the indexes, checks, column families and comments.
            let create = self.show_create(DefinitionKind::Table, &target).await?;
            let (alone, removed) = without_foreign_keys(&create);
            if removed == dump.foreign_keys.len() {
                dump.create = alone;
            } else {
                dump.create = create;
                dump.foreign_keys.clear();
            }
        } else {
            dump.create = self.create_table(schema, table, crate::ddl::create_table_alone).await?;
            let indexes = self
                .rows(
                    &format!("SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = {oid} AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid AND c.contype IN ('p', 'u', 'x')) ORDER BY 1"),
                    &[],
                )
                .await?;
            dump.after.extend(indexes.iter().map(|r| r.get::<_, String>(0)));
            if let Some(text) = &table.description {
                dump.after.push(format!("COMMENT ON TABLE {target} IS {}", q(text)));
            }
            for c in &table.columns {
                if let Some(text) = &c.description {
                    dump.after.push(format!("COMMENT ON COLUMN {target}.{} IS {}", qi(&c.name), q(text)));
                }
            }
        }
        // Sequences of serial and identity columns. Servers before 10 cannot
        // answer this; their dump has the tables without them.
        let sequences = self
            .rows(
                &format!(
                    "SELECT a.attname::text, quote_ident(n.nspname) || '.' || quote_ident(s.relname), d.deptype::text, a.attidentity::text, pg_sequence_last_value(s.oid)::int8
                     FROM pg_depend d
                     JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
                     JOIN pg_namespace n ON n.oid = s.relnamespace
                     JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
                     WHERE d.refobjid = {oid} AND d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
                     ORDER BY 1"
                ),
                &[],
            )
            .await
            .unwrap_or_default();
        for r in &sequences {
            let (column, sequence, kind, identity, last): (String, String, String, String, Option<i64>) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
            let place = if kind == "i" {
                if !cockroach {
                    let when = if identity == "a" { "ALWAYS" } else { "BY DEFAULT" };
                    dump.after.push(format!("ALTER TABLE {target} ALTER COLUMN {} ADD GENERATED {when} AS IDENTITY", qi(&column)));
                }
                format!("pg_get_serial_sequence({}, {})", q(&target), q(&column))
            } else {
                dump.before.push(format!("CREATE SEQUENCE IF NOT EXISTS {sequence}"));
                dump.after.push(format!("ALTER SEQUENCE {sequence} OWNED BY {target}.{}", qi(&column)));
                q(&sequence)
            };
            if self.flavor == Flavor::Yugabyte {
                // pg_sequence_last_value is always NULL there.
                let rows = self.rows(&format!("SELECT last_value::int8, is_called FROM {sequence}"), &[]).await?;
                if let Some(r) = rows.first() {
                    dump.after_rows.push(format!("SELECT pg_catalog.setval({place}, {}, {})", r.get::<_, i64>(0), r.get::<_, bool>(1)));
                }
            } else if let Some(last) = last {
                dump.after_rows.push(format!("SELECT pg_catalog.setval({place}, {last})"));
            }
        }
        Ok(dump)
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        // The extended protocol, never a simple query: the server refuses a
        // second statement, which a simple query would run.
        if self.flavor == Flavor::Cockroach {
            let t = tokens(sql, POSTGRES);
            if matches!(lead(&t), "EXPLAIN" | "ANALYZE" | "ANALYSE") {
                bail!("{} statements have no plan", lead(&t));
            }
            let rows = self.rows(&format!("EXPLAIN (VERBOSE) {sql}"), &[]).await?;
            let text = rows.iter().map(|r| r.get::<_, Option<String>>(0).unwrap_or_default()).collect::<Vec<_>>().join("\n");
            return Ok(Plan { format: PlanFormat::Text, text });
        }
        let rows = self.rows(&format!("EXPLAIN (FORMAT JSON) {sql}"), &[]).await?;
        let text = rows.iter().map(|r| r.get::<_, JsonText>(0).0).collect::<Vec<_>>().join("\n");
        Ok(Plan { format: PlanFormat::Json, text })
    }
}

/// One row of `pg_constraint` with its names resolved.
struct KeyRow {
    schema: String,
    table: String,
    name: String,
    kind: String,
    columns: Vec<String>,
    target: Option<(String, String)>,
    target_columns: Vec<String>,
}

impl PgConnection {
    /// The rows of a catalog query, in one round trip and without a named
    /// statement. Its columns must have built-in types.
    async fn rows(&self, sql: &str, params: &[(&(dyn ToSql + Sync), Type)]) -> Result<Vec<Row>> {
        self.client.query_typed(sql, params).await.map_err(describe)
    }

    /// Where the TimescaleDB extension lives, when the database has it.
    async fn timescale_schema(&self) -> Option<String> {
        if self.flavor != Flavor::Postgres {
            return None;
        }
        let sql = "SELECT n.nspname::text FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'timescaledb'";
        self.rows(sql, &[]).await.ok()?.first().map(|r| r.get(0))
    }

    async fn constraints(&self, schemas: &[String]) -> Result<Vec<KeyRow>> {
        let from = "FROM pg_constraint con
                 JOIN pg_class t ON t.oid = con.conrelid
                 JOIN pg_namespace n ON n.oid = t.relnamespace
                 LEFT JOIN pg_class ft ON ft.oid = con.confrelid
                 LEFT JOIN pg_namespace fn ON fn.oid = ft.relnamespace
                 WHERE n.nspname = ANY($1) AND con.contype IN ('p','f','u')";
        let names = "n.nspname, t.relname, con.conname, con.contype::text, fn.nspname, ft.relname";
        let row = |r: &Row, columns: Vec<String>, target_columns: Vec<String>| KeyRow {
            schema: r.get(0),
            table: r.get(1),
            name: r.get(2),
            kind: r.get(3),
            columns,
            target: r.get::<_, Option<String>>(4).zip(r.get::<_, Option<String>>(5)),
            target_columns,
        };
        if self.flavor != Flavor::Cockroach {
            let sql = format!(
                "SELECT {names},
                        ARRAY(SELECT a.attname FROM unnest(con.conkey) WITH ORDINALITY k(n, i)
                              JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n ORDER BY k.i)::text[],
                        ARRAY(SELECT a.attname FROM unnest(con.confkey) WITH ORDINALITY k(n, i)
                              JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n ORDER BY k.i)::text[]
                 {from}"
            );
            return Ok(self.rows(&sql, &[(&schemas, Type::TEXT_ARRAY)]).await?.iter().map(|r| row(r, r.get(6), r.get(7))).collect());
        }
        // CockroachDB scans pg_attribute once per correlated subquery: read
        // the names of the tables involved in one query instead.
        let sql = format!("SELECT {names}, con.conkey::int4[], con.confkey::int4[], con.conrelid::oid, con.confrelid::oid {from}");
        let rows = self.rows(&sql, &[(&schemas, Type::TEXT_ARRAY)]).await?;
        let mut oids: Vec<u32> = rows.iter().flat_map(|r| [r.get::<_, Option<u32>>(8), r.get::<_, Option<u32>>(9)]).flatten().filter(|o| *o != 0).collect();
        oids.sort_unstable();
        oids.dedup();
        let attributes = self
            .rows("SELECT attrelid::oid, attnum::int4, attname::text FROM pg_attribute WHERE attnum > 0 AND attrelid = ANY($1)", &[(&oids, Type::OID_ARRAY)])
            .await?;
        let attributes: std::collections::HashMap<(u32, i32), String> = attributes.iter().map(|r| ((r.get(0), r.get(1)), r.get(2))).collect();
        let resolve = |r: &Row, key: usize, table: usize| -> Vec<String> {
            let table = r.get::<_, Option<u32>>(table).unwrap_or(0);
            let numbers: Vec<Option<i32>> = r.get::<_, Option<Vec<Option<i32>>>>(key).unwrap_or_default();
            numbers.into_iter().flatten().filter_map(|n| attributes.get(&(table, n)).cloned()).collect()
        };
        Ok(rows.iter().map(|r| row(r, resolve(r, 6, 8), resolve(r, 7, 9))).collect())
    }

    /// CockroachDB's own text, with what the catalog functions leave out
    /// (column families, sharding, partitions, TTL).
    async fn show_create(&self, kind: DefinitionKind, target: &str) -> Result<String> {
        let what = match kind {
            DefinitionKind::Table => "TABLE",
            DefinitionKind::View => "VIEW",
            DefinitionKind::Function => "FUNCTION",
            DefinitionKind::Procedure => "PROCEDURE",
        };
        let rows = self.rows(&format!("SELECT create_statement::text FROM [SHOW CREATE {what} {target}]"), &[]).await?;
        if rows.is_empty() {
            bail!("{target} not found");
        }
        Ok(rows.iter().map(|r| format!("{};", r.get::<_, String>(0).trim_end().trim_end_matches(';'))).collect::<Vec<_>>().join("\n\n"))
    }

    /// TimescaleDB's text for a continuous aggregate: the view itself reads
    /// an internal table.
    async fn continuous_aggregate(&self, schema: &str, name: &str) -> Result<Option<String>> {
        if self.timescale_schema().await.is_none() {
            return Ok(None);
        }
        let rows = self
            .rows(
                "SELECT view_definition::text, materialized_only FROM timescaledb_information.continuous_aggregates WHERE view_schema::text = $1 AND view_name::text = $2",
                &[(&schema, Type::TEXT), (&name, Type::TEXT)],
            )
            .await?;
        Ok(rows.first().map(|r| {
            format!(
                "CREATE MATERIALIZED VIEW {}.{} WITH (timescaledb.continuous, timescaledb.materialized_only = {}) AS\n{}\nWITH NO DATA;",
                qi(schema),
                qi(name),
                r.get::<_, bool>(1),
                r.get::<_, String>(0).trim_end().trim_end_matches(';')
            )
        }))
    }

    /// `build`'s text with what the cached metadata does not hold: generated
    /// columns, YugabyteDB's key order and TimescaleDB's partitioning.
    async fn create_table(&self, schema: &str, table: &RelationMeta, build: fn(Dialect, &str, &RelationMeta) -> String) -> Result<String> {
        let target = format!("{}.{}", qi(schema), qi(&table.name));
        let oid = format!("{}::regclass", q(&target));
        let mut table = table.clone();
        if self.version >= 120_000 {
            let generated = self
                .rows(
                    &format!(
                        "SELECT a.attname::text, pg_get_expr(d.adbin, d.adrelid), a.attgenerated::text FROM pg_attribute a
                         JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE a.attrelid = {oid} AND a.attgenerated::text <> ''"
                    ),
                    &[],
                )
                .await?;
            for r in &generated {
                let (name, expression, kind): (String, String, String) = (r.get(0), r.get(1), r.get(2));
                if let Some(c) = table.columns.iter_mut().find(|c| c.name == name) {
                    let stored = if kind == "v" { "VIRTUAL" } else { "STORED" };
                    c.data_type.push_str(&format!(" GENERATED ALWAYS AS ({expression}) {stored}"));
                    c.default_value = None;
                }
            }
        }
        let mut text = build(Dialect::Postgres, schema, &table);
        if self.flavor == Flavor::Yugabyte {
            let key = self
                .rows(
                    &format!(
                        "SELECT a.attname::text, o.opt::int4 FROM pg_constraint c
                         JOIN pg_index i ON i.indexrelid = c.conindid
                         CROSS JOIN LATERAL unnest(i.indkey::int2[], i.indoption::int2[]) WITH ORDINALITY o(attnum, opt, ord)
                         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = o.attnum
                         WHERE c.contype = 'p' AND c.conrelid = {oid} AND o.ord <= i.indnkeyatts ORDER BY o.ord"
                    ),
                    &[],
                )
                .await?;
            let key: Vec<(String, i32)> = key.iter().map(|r| (r.get(0), r.get(1))).collect();
            let plain = key.iter().map(|(c, _)| qi(c)).collect::<Vec<_>>().join(", ");
            text = text.replacen(&format!("PRIMARY KEY ({plain})"), &format!("PRIMARY KEY ({})", yugabyte_key(&key)), 1);
        }
        if let Some(extension) = self.timescale_schema().await {
            let dimensions = self
                .rows(
                    "SELECT column_name::text, dimension_type::text, time_interval::text, integer_interval::int8, num_partitions::int4
                     FROM timescaledb_information.dimensions WHERE hypertable_schema::text = $1 AND hypertable_name::text = $2 ORDER BY dimension_number",
                    &[(&schema, Type::TEXT), (&table.name, Type::TEXT)],
                )
                .await?;
            for (i, r) in dimensions.iter().enumerate() {
                let (column, partitions): (String, Option<i32>) = (q(&r.get::<_, String>(0)), r.get(4));
                let e = qi(&extension);
                let by = match (partitions, r.get::<_, Option<String>>(2), r.get::<_, Option<i64>>(3)) {
                    (Some(n), ..) => format!("{e}.by_hash({column}, {n})"),
                    (_, Some(interval), _) => format!("{e}.by_range({column}, INTERVAL {})", q(&interval)),
                    (_, _, Some(n)) => format!("{e}.by_range({column}, {n}::bigint)"),
                    _ => format!("{e}.by_range({column})"),
                };
                // The table's own indexes follow it in the text or the dump.
                let call = if i == 0 { format!("create_hypertable({}, {by}, create_default_indexes => FALSE)", q(&target)) } else { format!("add_dimension({}, {by})", q(&target)) };
                text.push_str(&format!("\nSELECT {e}.{call};"));
            }
        }
        Ok(text)
    }

    /// Runs `sql`, sending the server a CancelRequest when `cancel` fires or
    /// the result is full.
    async fn stream(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let token = self.client.cancel_token();
        let (connector, server) = (self.connector.clone(), self.server.clone());
        let local = CancellationToken::new();
        let watcher = {
            let (cancel, local) = (cancel.clone(), local.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = local.cancelled() => {}
                }
                let _ = tokio::time::timeout(CANCEL_WAIT, send_cancel(token, connector, server)).await;
            })
        };
        let result = tokio::select! {
            biased;
            r = self.run(sql, out, &local) => Some(r),
            _ = async { cancel.cancelled().await; tokio::time::sleep(CANCEL_WAIT).await } => None,
        };
        if cancel.is_cancelled() || local.is_cancelled() {
            // Sent late, the request would stop the next statement.
            let wait = if cancel.is_cancelled() { Duration::from_millis(400) } else { CANCEL_WAIT };
            let _ = tokio::time::timeout(wait, watcher).await;
        } else {
            watcher.abort();
        }
        match result {
            None => bail!("query cancelled"),
            Some(Err(_)) if cancel.is_cancelled() => bail!("query cancelled"),
            Some(Err(_)) if local.is_cancelled() => Ok(()),
            Some(r) => r,
        }
    }

    async fn run(&self, sql: &str, out: &ResultSet, stop: &CancellationToken) -> Result<()> {
        if self.pooled {
            return self.run_simple(sql, out, stop).await;
        }
        let stmt = match self.client.prepare(sql).await {
            Ok(s) => s,
            // Multi-statement scripts and some utility commands cannot be
            // prepared; run them with the simple protocol.
            Err(e) if !self.read_only && (e.as_db_error().is_some_and(|d| d.code().code() == "42601") || sql.contains(';')) => {
                return self.run_simple(sql, out, stop).await;
            }
            Err(e) => return Err(describe(e)),
        };
        if stmt.columns().is_empty() {
            let n = self.client.execute(&stmt, &[]).await.map_err(describe)?;
            out.set_rows_affected(n);
            return Ok(());
        }
        let specs: Vec<ColSpec> = stmt
            .columns()
            .iter()
            .map(|c| ColSpec { name: c.name().to_string(), db_type: c.type_().name().to_string(), kind: kind_of(c.type_()) })
            .collect();
        let n = specs.len();
        let mut w = BatchWriter::new(out, &specs);
        let stream = self.client.query_raw(&stmt, std::iter::empty::<i32>()).await.map_err(describe)?;
        pin_mut!(stream);
        while let Some(row) = stream.try_next().await.map_err(describe)? {
            let vals: Vec<Val> = (0..n).map(|i| row.try_get::<_, AnyVal>(i).map(|v| v.0).unwrap_or(Val::Null)).collect();
            if !w.push_row(vals) {
                stop.cancel();
                // Until the server stops, so the request cannot hit the next statement.
                let _ = tokio::time::timeout(CANCEL_WAIT, async { while let Ok(Some(_)) = stream.try_next().await {} }).await;
                break;
            }
        }
        Ok(())
    }

    /// The simple protocol: every value is text and the column types are not
    /// known. Used for scripts and behind a transaction pooler.
    async fn run_simple(&self, sql: &str, out: &ResultSet, stop: &CancellationToken) -> Result<()> {
        // Stopping a script would also undo the statements after the result.
        let script = statements(&tokens(sql, POSTGRES)) > 1;
        let stream = self.client.simple_query_raw(sql).await.map_err(describe)?;
        pin_mut!(stream);
        let (mut affected, mut results, mut full) = (0u64, 0usize, false);
        let mut writer: Option<BatchWriter> = None;
        while let Some(m) = stream.try_next().await.map_err(describe)? {
            match m {
                SimpleQueryMessage::RowDescription(cols) => {
                    results += 1;
                    if writer.is_none() {
                        let specs: Vec<ColSpec> =
                            cols.iter().map(|c| ColSpec { name: c.name().to_string(), db_type: "text".into(), kind: Kind::Text }).collect();
                        writer = Some(BatchWriter::new(out, &specs));
                    }
                }
                SimpleQueryMessage::Row(r) => {
                    if let Some(w) = writer.as_mut().filter(|_| results == 1 && !full) {
                        full = !w.push_row((0..r.len()).map(|i| r.get(i).map_or(Val::Null, |s| Val::Text(s.to_string()))));
                        if full && !script {
                            stop.cancel();
                            let _ = tokio::time::timeout(CANCEL_WAIT, async { while let Ok(Some(_)) = stream.try_next().await {} }).await;
                            break;
                        }
                    }
                }
                SimpleQueryMessage::CommandComplete(n) => affected += n,
                _ => {}
            }
        }
        if results > 1 {
            out.add_message(format!("The script returned {results} results; only the first one is shown."));
        }
        if writer.is_none() {
            out.set_rows_affected(affected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(ndigits: i16, weight: i16, sign: u16, dscale: i16, digits: &[i16]) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [ndigits, weight, sign as i16, dscale] {
            v.extend_from_slice(&x.to_be_bytes());
        }
        for d in digits {
            v.extend_from_slice(&d.to_be_bytes());
        }
        v
    }

    #[test]
    fn decodes_numeric_exactly() {
        // 12345678901234567890123456789.0123 (beyond rust_decimal's range)
        let raw = numeric(9, 7, 0, 4, &[1, 2345, 6789, 123, 4567, 8901, 2345, 6789, 123]);
        assert_eq!(numeric_to_string(&raw).unwrap(), "12345678901234567890123456789.0123");
        assert_eq!(numeric_to_string(&numeric(1, -1, 0x4000, 3, &[500])).unwrap(), "-0.050");
        assert_eq!(numeric_to_string(&numeric(0, 0, 0, 0, &[])).unwrap(), "0");
        assert_eq!(numeric_to_string(&numeric(1, 1, 0, 0, &[7])).unwrap(), "70000");
    }

    #[test]
    fn formats_intervals() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&(3_723_500_000i64).to_be_bytes());
        raw.extend_from_slice(&2i32.to_be_bytes());
        raw.extend_from_slice(&14i32.to_be_bytes());
        assert_eq!(interval_to_string(&raw).unwrap(), "1 year 2 mons 2 days 01:02:03.5");
    }

    fn text(ty: &Type, parts: &[&[u8]]) -> String {
        match decode(ty, &parts.concat()).unwrap() {
            Val::Text(s) => s,
            v => panic!("{v:?}"),
        }
    }

    fn extension(name: &str) -> Type {
        Type::new(name.into(), 50_000, PgKind::Simple, "public".into())
    }

    /// Each of these is valid UTF-8, or close to it, and is not text.
    #[test]
    fn binary_types_are_not_shown_as_text() {
        let (one, two) = (1f32.to_be_bytes(), 2.5f32.to_be_bytes());
        assert_eq!(text(&extension("vector"), &[&[0, 2, 0, 0], &one, &two]), "[1,2.5]");
        assert_eq!(text(&extension("halfvec"), &[&[0, 2, 0, 0, 0x3c, 0, 0xc1, 0]]), "[1,-2.5]");
        assert_eq!(text(&extension("sparsevec"), &[&[0, 0, 0, 5, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2], &two]), "{3:2.5}/5");
        assert_eq!(text(&extension("geometry"), &[&[1, 1, 0, 0]]), "01010000");
        assert_eq!(text(&Type::INET, &[&[2, 32, 0, 4, 10, 0, 0, 1]]), "10.0.0.1");
        assert_eq!(text(&Type::INET, &[&[2, 24, 0, 4, 10, 0, 0, 1]]), "10.0.0.1/24");
        assert_eq!(text(&Type::CIDR, &[&[3, 128, 1, 16], &[0; 15], &[1]]), "::1/128");
        assert_eq!(text(&Type::MACADDR, &[&[8, 0, 0x2b, 1, 2, 3]]), "08:00:2b:01:02:03");
        assert_eq!(text(&Type::VARBIT, &[&[0, 0, 0, 5, 0b1010_1000]]), "10101");
        assert_eq!(text(&Type::MONEY, &[&(-1234i64).to_be_bytes()]), "-12.34");
        assert_eq!(text(&Type::TIMETZ, &[&3_723_500_000i64.to_be_bytes(), &10_800i32.to_be_bytes()]), "01:02:03.5-03:00");
        assert_eq!(text(&Type::PG_LSN, &[&0x16_B374_D848u64.to_be_bytes()]), "16/B374D848");
        assert_eq!(text(&Type::POINT, &[&1.5f64.to_be_bytes(), &2f64.to_be_bytes()]), "(1.5,2)");
        assert_eq!(text(&Type::TIMESTAMPTZ, &[&i64::MAX.to_be_bytes()]), "infinity");
        assert_eq!(text(&Type::DATE, &[&i32::MIN.to_be_bytes()]), "-infinity");
        // Position 2 with weight A, then position 5.
        assert_eq!(text(&Type::TS_VECTOR, &[&[0, 0, 0, 1], b"cat\0", &[0, 2, 0xc0, 2, 0, 5]]), "'cat':2A,5");
        // 'a' & !( 'b' | 'c' ): the right side comes first.
        let query: &[&[u8]] = &[&[0, 0, 0, 6, 2, 2, 2, 1, 2, 3], &[1, 0, 0], b"c\0", &[1, 0, 0], b"b\0", &[1, 0, 1], b"a\0"];
        assert_eq!(text(&Type::TSQUERY, query), "'a':* & !( 'b' | 'c' )");
        let unknown = AnyVal::from_sql(&extension("mystery"), &[0, 0, 0, 1]).unwrap().0;
        assert_eq!(unknown, Val::Bytes(vec![0, 0, 0, 1]));
        // Short data is shown raw, never as NULL.
        assert_eq!(AnyVal::from_sql(&extension("vector"), &[0, 9, 0, 0]).unwrap().0, Val::Bytes(vec![0, 9, 0, 0]));
    }

    #[test]
    fn nested_values_use_the_server_text_form() {
        let int = |n: i32| [&4i32.to_be_bytes()[..], &n.to_be_bytes()].concat();
        let head = |ty: Type, dims: &[i32]| {
            let mut v = [&(dims.len() as i32).to_be_bytes()[..], &[0; 4], &ty.oid().to_be_bytes()].concat();
            for d in dims {
                v.extend([d.to_be_bytes(), 1i32.to_be_bytes()].concat());
            }
            v
        };
        assert_eq!(text(&Type::INT4_ARRAY, &[&head(Type::INT4, &[2, 2]), &int(1), &int(2), &int(3), &(-1i32).to_be_bytes()]), "{{1,2},{3,NULL}}");
        let word = |s: &str| [&(s.len() as i32).to_be_bytes()[..], s.as_bytes()].concat();
        assert_eq!(text(&Type::TEXT_ARRAY, &[&head(Type::TEXT, &[4]), &word("a\"b\\"), &word(""), &word("null"), &word("x")]), r#"{"a\"b\\","","null",x}"#);
        assert_eq!(text(&Type::INT4_RANGE, &[&[0x02], &int(1), &int(9)]), "[1,9)");
        assert_eq!(text(&Type::INT4_RANGE, &[&[0x12], &int(1)]), "[1,)");
        assert_eq!(text(&Type::INT4_RANGE, &[&[0x01]]), "empty");
        assert_eq!(text(&Type::RECORD, &[&2i32.to_be_bytes(), &Type::INT4.oid().to_be_bytes(), &int(7), &Type::TEXT.oid().to_be_bytes(), &word("a b")]), "(7,\"a b\")");
    }

    fn params(endpoint: &str, options: &[(&str, OptionValue)]) -> ConnectParams {
        let mut config = ConnectionConfig::new(Dialect::Postgres);
        config.endpoint = endpoint.into();
        config.options = options.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        ConnectParams { config, password: None }
    }

    #[test]
    fn tls_never_goes_below_what_was_asked() {
        let policy = |endpoint: &str, options: &[(&str, OptionValue)]| {
            let s = build_config(&params(endpoint, options)).unwrap();
            (s.cfg.get_ssl_mode(), s.verify)
        };
        let (yes, no, text) = (OptionValue::Bool(true), OptionValue::Bool(false), |s: &str| OptionValue::Text(s.into()));
        assert_eq!(policy("h/db", &[]), (SslMode::Prefer, false));
        assert_eq!(policy("h/db", &[("ssl", yes.clone())]), (SslMode::Require, false));
        assert_eq!(policy("h/db", &[("ssl", no.clone())]), (SslMode::Disable, false));
        assert_eq!(policy("h/db", &[("tls", yes.clone())]), (SslMode::Require, true));
        assert_eq!(policy("h/db", &[("tls", yes.clone()), ("trustServerCertificate", yes.clone())]), (SslMode::Require, false));
        assert_eq!(policy("postgres://h/db?sslmode=disable", &[("tls", yes.clone())]), (SslMode::Require, true));
        // The URL's own mode holds when no option says otherwise.
        assert_eq!(policy("postgres://h/db?sslmode=require", &[("tls", no.clone())]), (SslMode::Require, false));
        assert_eq!(policy("postgres://h/db?sslmode=verify-full", &[]), (SslMode::Require, true));
        assert_eq!(policy("h/db?sslmode=require", &[]), (SslMode::Require, false));
        assert_eq!(policy("postgres://h/db?sslmode=REQUIRE", &[]), (SslMode::Require, false));
        assert_eq!(policy("postgres://h/db?ssl=true", &[]), (SslMode::Require, false));
        assert!(build_config(&params("postgres://h/db?sslmode=requird", &[])).is_err());
        assert_eq!(policy("host=h sslmode='verify-full'", &[]), (SslMode::Require, true));
        assert_eq!(policy("postgres://h/db?sslmode=require", &[("sslmode", text("disable"))]), (SslMode::Disable, false));
        for product in ["supabase", "neon"] {
            assert_eq!(policy("h/db", &[("product", text(product))]), (SslMode::Require, true));
            assert_eq!(policy("h/db", &[("product", text(product)), ("sslmode", text("disable")), ("trustServerCertificate", yes.clone())]), (SslMode::Require, false));
        }
    }

    #[test]
    fn reads_pasted_connection_strings() {
        let build = |endpoint: &str, options: &[(&str, OptionValue)]| build_config(&params(endpoint, options)).unwrap();
        let s = build("postgresql://u:p%3F@h.neon.tech/db?sslmode=require&channel_binding=require&sslrootcert=C%3A%5Cca.pem&jit=off", &[]);
        assert_eq!((s.cfg.get_user(), s.cfg.get_password(), s.cfg.get_dbname()), (Some("u"), Some(&b"p?"[..]), Some("db")));
        assert_eq!(s.root_cert.as_deref(), Some("C:\\ca.pem"));
        assert_eq!(s.cfg.get_channel_binding(), tokio_postgres::config::ChannelBinding::Require);
        assert!(!s.pooled);
        let s = build("postgres://u:a/b?c@h/db?ssl=true", &[]);
        assert_eq!((s.cfg.get_password(), s.cfg.get_dbname()), (Some(&b"a/b?c"[..]), Some("db")));
        assert_eq!(build("postgres://h:5432/db?jit=a@b", &[]).cfg.get_dbname(), Some("db"));
        let s = build("host=h user='a b' supa=1 dbname=d", &[]);
        assert_eq!((s.cfg.get_user(), s.cfg.get_dbname(), s.cfg.get_ports()), (Some("a b"), Some("d"), &[5432][..]));
        assert!(build("postgres://postgres.ref:p@aws-0-us.pooler.supabase.com:6543/postgres", &[]).pooled);
        assert!(!build("postgres://postgres.ref:p@aws-0-us.pooler.supabase.com:5432/postgres", &[]).pooled);
        assert!(build("postgres://u@h/db?pgbouncer=true", &[]).pooled);
        let crdb = [("product", OptionValue::Text("cockroachdb".into()))];
        for (endpoint, port) in [("h", 26257), ("h:1/db", 1), ("postgres://u@h/db", 26257), ("postgres://u@h:5432/db", 5432), ("host=h", 26257)] {
            assert_eq!(build(endpoint, &crdb).cfg.get_ports(), [port], "{endpoint}");
        }
        assert_eq!(build("h", &crdb).cfg.get_dbname(), Some("defaultdb"));
    }

    #[test]
    fn read_only_connections_refuse_writes() {
        let check = |sql: &str| check_read_only(sql, Flavor::Postgres, false).is_ok();
        for sql in ["select 1", "(select 1) ;", "/* a /* b */ */ with x as (select 1) table x", "select ';' , $a$ ; $a$, E'\\';'", "select \"insert\" from t", "show search_path", "select count(*) from dblink_log"] {
            assert!(check(sql), "{sql}");
        }
        for sql in [
            "", "-- select 1", "delete from t", "select 1; delete from t", "select 1 -- x\r; delete from t", "commit", "set transaction_read_only = off",
            "do $$ begin end $$", "copy t to program 'x'", "call p()", "select pg_terminate_backend(1)", "select \"lo_export\"(1, 'x')",
            "select dblink_exec('', 'delete from t')", "select U&\"\\0064blink\"('')", "select E'a'\n'\\'', pg_terminate_backend(123)--'", "select extensions.http_post('x', 'y', 'z')",
        ] {
            assert!(!check(sql), "{sql}");
        }
        assert!(check_read_only("select * from [delete from t returning *]", Flavor::Cockroach, false).is_err());
        assert!(check_read_only("select E'\\'; delete from t'", Flavor::Postgres, true).is_err());
        assert!(check_read_only("select 1;", Flavor::Postgres, true).is_ok());
    }

    #[test]
    fn cockroach_foreign_keys_leave_the_table() {
        let create = "CREATE TABLE public.t (\n\tid INT8 NOT NULL,\n\tCONSTRAINT t_pkey PRIMARY KEY (id ASC),\n\tCONSTRAINT f FOREIGN KEY (id) REFERENCES public.p(id)\n) WITH (schema_locked = true);";
        let (alone, removed) = without_foreign_keys(create);
        assert_eq!(removed, 1);
        assert_eq!(alone, "CREATE TABLE public.t (\n\tid INT8 NOT NULL,\n\tCONSTRAINT t_pkey PRIMARY KEY (id ASC)\n) WITH (schema_locked = true);");
    }

    #[test]
    fn yugabyte_keys_keep_their_sharding() {
        let key = |options: &[i32]| yugabyte_key(&options.iter().enumerate().map(|(i, o)| (format!("c{i}"), *o)).collect::<Vec<_>>());
        assert_eq!(key(&[4, 3]), "\"c0\" HASH, \"c1\" DESC");
        assert_eq!(key(&[4, 4, 0]), "(\"c0\", \"c1\") HASH, \"c2\" ASC");
        assert_eq!(key(&[0]), "\"c0\" ASC");
    }
}
