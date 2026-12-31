//! Cassandra and ScyllaDB over the CQL protocol, through the `scylla` crate.
//!
//! CQL has no cancel request, no read-only mode, no plan and no count of
//! written rows. A cancel stops asking for pages, and the server ends the one
//! it is reading at its own timeout; a read-only connection accepts only a
//! `SELECT`, the one statement that cannot write.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use futures::StreamExt;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, ConnectionConfig, ConstraintKind, ConstraintMeta, DefinitionKind, Dialect, Driver,
    FunctionKind, FunctionMeta, IndexMeta, Plan, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use scylla::client::PoolSize;
use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::pager::QueryPager;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::errors::{
    ConnectionError, ConnectionPoolError, ConnectionSetupRequestErrorKind, DbError, MetadataError, MetadataFetchErrorKind, NewSessionError, NextPageError,
    NextRowError, PagerExecutionError, PrepareError, RequestAttemptError, RequestError, TranslationError, UseKeyspaceError,
};
use scylla::frame::response::result::{CollectionType, ColumnType, NativeType};
use scylla::frame::types::Consistency;
use scylla::policies::address_translator::{AddressTranslator, UntranslatedPeer};
use scylla::statement::Statement;
use scylla::value::{CqlValue, Row};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::trino::{Token, tokens};

const DEFAULT_PORT: u16 = 9042;
/// For one connection to one node, and for the whole sign-in.
const NODE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// For a contact point to accept, before the next one is tried.
const CONTACT_TIMEOUT: Duration = Duration::from_secs(5);
/// For a node to accept at the address it announces.
const REACH_TIMEOUT: Duration = Duration::from_millis(1500);
const PAGE_ROWS: usize = 1000;
const BATCH_BYTES: usize = 8 << 20;
/// Longer integers are shown in hexadecimal: writing them in decimal takes
/// time that grows with the square of their length.
const MAX_DECIMAL_BYTES: usize = 4096;
/// Zeros written around a decimal before it is shown with an exponent.
const MAX_ZEROS: i64 = 64;

// ───────────────────────── errors

/// The server's own message, without the driver's wrapping.
fn db_error(kind: &DbError, message: &str) -> anyhow::Error {
    let text = if message.is_empty() { kind.to_string() } else { message.to_string() };
    match kind {
        DbError::AuthenticationError => anyhow!("authentication failed: {text}"),
        _ => anyhow!(text),
    }
}

fn attempt_error(e: &RequestAttemptError) -> anyhow::Error {
    match e {
        RequestAttemptError::DbError(kind, message) => db_error(kind, message),
        other => anyhow!(other.to_string()),
    }
}

fn pool_error(e: &ConnectionPoolError) -> anyhow::Error {
    match e {
        ConnectionPoolError::Broken { last_connection_error: ConnectionError::ConnectionSetupRequestError(setup), .. } => match setup.get_error() {
            ConnectionSetupRequestErrorKind::DbError(kind, message) => db_error(kind, message),
            ConnectionSetupRequestErrorKind::MissingAuthentication => anyhow!("authentication failed: the server asks for a user and a password"),
            other => anyhow!(other.to_string()),
        },
        ConnectionPoolError::Broken { last_connection_error: ConnectionError::UseKeyspaceError(e), .. } => keyspace_error(e),
        ConnectionPoolError::Broken { last_connection_error, .. } => anyhow!("cannot connect: {last_connection_error}"),
        other => anyhow!(other.to_string()),
    }
}

fn keyspace_error(e: &UseKeyspaceError) -> anyhow::Error {
    match e {
        UseKeyspaceError::RequestError(e) => attempt_error(e),
        other => anyhow!(other.to_string()),
    }
}

fn page_error(e: &NextPageError) -> anyhow::Error {
    match e {
        NextPageError::RequestFailure(RequestError::LastAttemptError(e)) => attempt_error(e),
        NextPageError::RequestFailure(RequestError::ConnectionPoolError(e)) => pool_error(e),
        NextPageError::RequestFailure(RequestError::EmptyPlan) => anyhow!("no node to ask: check the local datacenter of the connection"),
        other => anyhow!(other.to_string()),
    }
}

fn row_error(e: &NextRowError) -> anyhow::Error {
    match e {
        NextRowError::NextPageError(e) => page_error(e),
        other => anyhow!(other.to_string()),
    }
}

fn query_error(e: &PagerExecutionError) -> anyhow::Error {
    match e {
        PagerExecutionError::NextPageError(e) => page_error(e),
        PagerExecutionError::UseKeyspaceError(e) => keyspace_error(e),
        PagerExecutionError::PrepareError(PrepareError::ConnectionPoolError(e)) => pool_error(e),
        PagerExecutionError::PrepareError(PrepareError::AllAttemptsFailed { first_attempt, .. }) => attempt_error(first_attempt),
        PagerExecutionError::SchemaAgreementError(e) => anyhow!("the statement ran, but the nodes did not agree on the new schema: {e}"),
        other => anyhow!(other.to_string()),
    }
}

fn session_error(e: &NewSessionError) -> anyhow::Error {
    match e {
        NewSessionError::MetadataError(MetadataError::ConnectionPoolError(e)) => pool_error(e),
        NewSessionError::MetadataError(MetadataError::FetchError(e)) => match &e.error {
            MetadataFetchErrorKind::PrepareError(e) => attempt_error(e),
            MetadataFetchErrorKind::NextRowError(e) => row_error(e),
            other => anyhow!(other.to_string()),
        },
        NewSessionError::UseKeyspaceError(e) => keyspace_error(e),
        other => anyhow!(other.to_string()),
    }
}

// ───────────────────────── addresses and TLS

/// Contact points as `host:port`, and the keyspace, of `host[:port],…/keyspace`.
fn contacts(endpoint: &str) -> (Vec<String>, Option<String>) {
    let endpoint = endpoint.split_once("://").map_or(endpoint, |(_, r)| r);
    let (hosts, keyspace) = endpoint.split_once('/').unwrap_or((endpoint, ""));
    let hosts: Vec<&str> = hosts.split(',').map(str::trim).filter(|h| !h.is_empty()).collect();
    let hosts = if hosts.is_empty() { vec!["localhost"] } else { hosts };
    let address = |h: &str| {
        let e = crate::endpoint::parse_host_endpoint(h);
        let port = e.port.unwrap_or(DEFAULT_PORT);
        if e.host.contains(':') { format!("[{}]:{port}", e.host) } else { format!("{}:{port}", e.host) }
    };
    let keyspace = keyspace.split('?').next().unwrap_or_default().trim();
    (hosts.into_iter().map(address).collect(), Some(keyspace.to_string()).filter(|k| !k.is_empty()))
}

/// Reaches a node through the contact point when the address it announces does
/// not answer: behind a port mapping or a tunnel that is its address inside the
/// container or the private network. Any node can run any statement.
struct ThroughContact(SocketAddr);

#[async_trait]
impl AddressTranslator for ThroughContact {
    async fn translate_address(&self, peer: &UntranslatedPeer) -> Result<SocketAddr, TranslationError> {
        let own = peer.untranslated_address();
        if own == self.0 || !own.ip().is_unspecified() && dial(own, REACH_TIMEOUT).await.is_ok() {
            return Ok(own);
        }
        tracing::debug!("the node at {own} is reached through {}", self.0);
        Ok(self.0)
    }
}

/// The address that accepted a connection.
async fn dial(to: impl tokio::net::ToSocketAddrs, limit: Duration) -> std::io::Result<SocketAddr> {
    let stream = tokio::time::timeout(limit, tokio::net::TcpStream::connect(to)).await.map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    stream.peer_addr()
}

/// The first contact point that answers.
async fn first_reachable(contacts: &[String]) -> Result<SocketAddr> {
    let mut failures = vec![];
    for contact in contacts {
        match dial(contact, CONTACT_TIMEOUT).await {
            Ok(address) => return Ok(address),
            Err(e) => failures.push(format!("{contact}: {e}")),
        }
    }
    bail!("cannot connect to {}", failures.join("; "))
}

/// Checks a node's certificate against the names in the connection's address
/// as well: the driver knows the nodes only by IP, and certificates usually
/// hold names.
#[derive(Debug)]
struct NodeVerifier {
    /// None accepts any certificate (`trustServerCertificate`).
    verifier: Option<Arc<WebPkiServerVerifier>>,
    names: Vec<ServerName<'static>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NodeVerifier {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(verifier) = &self.verifier else { return Ok(ServerCertVerified::assertion()) };
        verifier.verify_server_cert(cert, chain, name, ocsp, now).or_else(|e| {
            self.names.iter().find_map(|n| verifier.verify_server_cert(cert, chain, n, ocsp, now).ok()).ok_or(e)
        })
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config(trust: bool, contacts: &[String]) -> Result<Arc<rustls::ClientConfig>> {
    // Named, because two providers are compiled in and rustls would not choose.
    #[expect(deprecated)] // Only for having no post-quantum key exchange.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = if trust {
        None
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() {
            bail!("no trusted certificate authority was found on this computer");
        }
        Some(WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?)
    };
    let names = contacts.iter().filter_map(|c| ServerName::try_from(crate::endpoint::parse_host_endpoint(c).host).ok()).collect();
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NodeVerifier { verifier, names, provider }))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

// ───────────────────────── values

/// The type as CQL writes it.
fn cql_type(t: &ColumnType) -> String {
    let frozen = |frozen: bool, text: String| if frozen { format!("frozen<{text}>") } else { text };
    match t {
        ColumnType::Native(n) => n.to_string(),
        ColumnType::Collection { frozen: f, typ } => frozen(
            *f,
            match typ {
                CollectionType::List(e) => format!("list<{}>", cql_type(e)),
                CollectionType::Set(e) => format!("set<{}>", cql_type(e)),
                CollectionType::Map(k, v) => format!("map<{}, {}>", cql_type(k), cql_type(v)),
                other => format!("{other:?}"),
            },
        ),
        ColumnType::Vector { typ, dimensions } => format!("vector<{}, {dimensions}>", cql_type(typ)),
        ColumnType::UserDefinedType { frozen: f, definition } => frozen(*f, definition.name.to_string()),
        ColumnType::Tuple(items) => format!("tuple<{}>", items.iter().map(cql_type).collect::<Vec<_>>().join(", ")),
        other => format!("{other:?}"),
    }
}

fn kind_of(t: &ColumnType) -> Kind {
    match t {
        ColumnType::Native(NativeType::Boolean) => Kind::Bool,
        ColumnType::Native(NativeType::TinyInt | NativeType::SmallInt | NativeType::Int | NativeType::BigInt | NativeType::Counter) => Kind::Int,
        ColumnType::Native(NativeType::Float | NativeType::Double) => Kind::Float,
        ColumnType::Native(NativeType::Blob) => Kind::Bytes,
        _ => Kind::Text,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold("0x".to_string(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Decimal text of a big-endian two's complement integer.
fn integer(bytes: &[u8]) -> String {
    if bytes.len() > MAX_DECIMAL_BYTES {
        return hex(bytes);
    }
    let negative = bytes.first().is_some_and(|b| b & 0x80 != 0);
    let mut magnitude = bytes.to_vec();
    if negative {
        let mut carry = true;
        for b in magnitude.iter_mut().rev() {
            let (n, c) = (!*b).overflowing_add(carry as u8);
            (*b, carry) = (n, c);
        }
    }
    // Groups of nine digits, the lowest first.
    let mut groups: Vec<u32> = vec![];
    for b in magnitude {
        let mut carry = u64::from(b);
        for g in &mut groups {
            let n = u64::from(*g) * 256 + carry;
            (*g, carry) = ((n % 1_000_000_000) as u32, n / 1_000_000_000);
        }
        if carry > 0 {
            groups.push(carry as u32);
        }
    }
    let Some(top) = groups.pop() else { return "0".into() };
    let mut out = format!("{}{top}", if negative { "-" } else { "" });
    for g in groups.iter().rev() {
        let _ = write!(out, "{g:09}");
    }
    out
}

fn decimal(bytes: &[u8], scale: i32) -> String {
    let digits = integer(bytes);
    if scale == 0 {
        return digits;
    }
    let (sign, digits) = digits.strip_prefix('-').map_or(("", digits.as_str()), |d| ("-", d));
    let (len, places) = (digits.len() as i64, i64::from(scale));
    if places < 0 || places - len > MAX_ZEROS || digits.starts_with("0x") {
        return format!("{sign}{digits}E{}", -places);
    }
    let digits = format!("{}{digits}", "0".repeat((places + 1 - len).max(0) as usize));
    let (whole, fraction) = digits.split_at(digits.len() - places as usize);
    format!("{sign}{whole}.{fraction}")
}

/// Text of a value that has no Arrow type here, as CQL would read it.
fn text(v: &CqlValue) -> String {
    match v {
        CqlValue::Ascii(s) | CqlValue::Text(s) => s.clone(),
        CqlValue::Boolean(b) => b.to_string(),
        CqlValue::Blob(b) => hex(b),
        CqlValue::Counter(c) => c.0.to_string(),
        CqlValue::Decimal(d) => {
            let (bytes, scale) = d.as_signed_be_bytes_slice_and_exponent();
            decimal(bytes, scale)
        }
        CqlValue::Varint(n) => integer(n.as_signed_bytes_be_slice()),
        CqlValue::Double(f) => f.to_string(),
        CqlValue::Float(f) => f.to_string(),
        CqlValue::Int(i) => i.to_string(),
        CqlValue::BigInt(i) => i.to_string(),
        CqlValue::SmallInt(i) => i.to_string(),
        CqlValue::TinyInt(i) => i.to_string(),
        CqlValue::Date(d) => {
            // Days, with 1970-01-01 in the middle of the range.
            let days = i64::from(d.0) - (1 << 31);
            let date = chrono::TimeDelta::try_days(days).and_then(|n| chrono::NaiveDate::default().checked_add_signed(n));
            date.map_or_else(|| format!("{days} days from 1970-01-01"), |d| d.to_string())
        }
        CqlValue::Time(t) => {
            let (seconds, nanos) = (t.0.div_euclid(1_000_000_000), t.0.rem_euclid(1_000_000_000));
            let clock = format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60);
            if nanos == 0 { clock } else { format!("{clock}.{}", format!("{nanos:09}").trim_end_matches('0')) }
        }
        CqlValue::Timestamp(t) => chrono::DateTime::from_timestamp_millis(t.0)
            .map_or_else(|| format!("{} ms from 1970-01-01", t.0), |t| t.format("%Y-%m-%d %H:%M:%S%.3f+0000").to_string()),
        CqlValue::Duration(d) => duration(d.months, d.days, d.nanoseconds),
        CqlValue::Inet(ip) => ip.to_string(),
        CqlValue::Uuid(u) => u.to_string(),
        CqlValue::Timeuuid(u) => u.to_string(),
        CqlValue::Empty => String::new(),
        other => {
            let mut out = String::new();
            write_json(Some(other), &mut out);
            out
        }
    }
}

/// `1y2mo3d4h5m6s7ns`, negative as a whole.
fn duration(months: i32, days: i32, nanos: i64) -> String {
    let mut out = String::new();
    if months < 0 || days < 0 || nanos < 0 {
        out.push('-');
    }
    let (months, days, nanos) = (months.unsigned_abs(), days.unsigned_abs(), nanos.unsigned_abs());
    let seconds = nanos / 1_000_000_000;
    let parts = [
        (u64::from(months / 12), "y"),
        (u64::from(months % 12), "mo"),
        (u64::from(days), "d"),
        (seconds / 3600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
        (nanos % 1_000_000_000, "ns"),
    ];
    for (n, unit) in parts.iter().filter(|p| p.0 > 0) {
        let _ = write!(out, "{n}{unit}");
    }
    if out.is_empty() { "0s".into() } else { out }
}

fn quote(s: &str, out: &mut String) {
    let _ = write!(out, "{}", serde_json::Value::from(s));
}

/// Nested values as JSON: a map or a user type is an object, the other
/// collections are arrays.
fn write_json(v: Option<&CqlValue>, out: &mut String) {
    fn list<'a>(items: impl Iterator<Item = Option<&'a CqlValue>>, out: &mut String) {
        out.push('[');
        for (i, item) in items.enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json(item, out);
        }
        out.push(']');
    }
    fn object<'a>(fields: impl Iterator<Item = (String, Option<&'a CqlValue>)>, out: &mut String) {
        out.push('{');
        for (i, (name, item)) in fields.enumerate() {
            if i > 0 {
                out.push(',');
            }
            quote(&name, out);
            out.push(':');
            write_json(item, out);
        }
        out.push('}');
    }
    match v {
        None => out.push_str("null"),
        Some(CqlValue::List(items) | CqlValue::Set(items) | CqlValue::Vector(items)) => list(items.iter().map(Some), out),
        Some(CqlValue::Tuple(items)) => list(items.iter().map(Option::as_ref), out),
        Some(CqlValue::Map(entries)) => object(entries.iter().map(|(k, v)| (text(k), Some(v))), out),
        Some(CqlValue::UserDefinedType { fields, .. }) => object(fields.iter().map(|(n, v)| (n.clone(), v.as_ref())), out),
        Some(v @ (CqlValue::Boolean(_) | CqlValue::Int(_) | CqlValue::BigInt(_) | CqlValue::SmallInt(_) | CqlValue::TinyInt(_) | CqlValue::Counter(_))) => {
            out.push_str(&text(v))
        }
        Some(CqlValue::Double(f)) if f.is_finite() => out.push_str(&f.to_string()),
        Some(CqlValue::Float(f)) if f.is_finite() => out.push_str(&f.to_string()),
        Some(v @ (CqlValue::Decimal(_) | CqlValue::Varint(_))) => {
            let n = text(v);
            if n.starts_with("0x") || n.starts_with("-0x") { quote(&n, out) } else { out.push_str(&n) }
        }
        Some(other) => quote(&text(other), out),
    }
}

fn value(v: Option<CqlValue>, kind: Kind) -> Val {
    match v {
        None => Val::Null,
        // A zero-length value, which only text and blobs can show.
        Some(CqlValue::Empty) => if kind == Kind::Text { Val::Text(String::new()) } else { Val::Null },
        Some(CqlValue::Boolean(b)) => Val::Bool(b),
        Some(CqlValue::TinyInt(i)) => Val::Int(i.into()),
        Some(CqlValue::SmallInt(i)) => Val::Int(i.into()),
        Some(CqlValue::Int(i)) => Val::Int(i.into()),
        Some(CqlValue::BigInt(i)) => Val::Int(i),
        Some(CqlValue::Counter(c)) => Val::Int(c.0),
        Some(CqlValue::Double(f)) => Val::Float(f),
        // Through text, so 0.1 stays 0.1.
        Some(CqlValue::Float(f)) => Val::Float(f.to_string().parse().unwrap_or(f.into())),
        Some(CqlValue::Blob(b)) => Val::Bytes(b),
        Some(CqlValue::Text(s) | CqlValue::Ascii(s)) => Val::Text(s),
        Some(other) => Val::Text(text(&other)),
    }
}

// ───────────────────────── statements

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn qi(s: &str) -> String {
    Dialect::Cassandra.quote_ident(s)
}

/// Fails unless `cql` is one SELECT, which in CQL never writes.
fn check_read_only(cql: &str) -> Result<()> {
    let refuse = |why: &str| anyhow!("This connection is read-only: {why}");
    let tokens = tokens(cql, &["--", "//"]).ok_or_else(|| refuse("the statement has an unfinished string or comment"))?;
    if !matches!(tokens.first(), Some((_, Token::Word(w))) if w.eq_ignore_ascii_case("SELECT")) {
        return Err(refuse("only SELECT can run"));
    }
    let end = tokens.iter().position(|(_, t)| *t == Token::Other(';')).unwrap_or(tokens.len());
    if tokens[end..].iter().any(|(_, t)| *t != Token::Other(';')) {
        return Err(refuse("run one statement at a time"));
    }
    Ok(())
}

/// The columns behind an index's `target` option: `c`, `values("C")`, or the
/// JSON of ScyllaDB's local indexes.
fn index_columns(target: &str) -> Vec<String> {
    if let Ok(serde_json::Value::Object(o)) = serde_json::from_str(target) {
        return ["pk", "ck"].iter().filter_map(|k| o.get(*k)?.as_array()).flatten().filter_map(|c| c.as_str()).map(String::from).collect();
    }
    let wrapped = ["values(", "keys(", "entries(", "full("].iter().find_map(|w| target.strip_prefix(w)).and_then(|t| t.strip_suffix(')'));
    let name = wrapped.unwrap_or(target);
    vec![name.strip_prefix('"').and_then(|n| n.strip_suffix('"')).map_or_else(|| name.to_string(), |n| n.replace("\"\"", "\""))]
}

pub struct CassandraDriver;

#[async_trait]
impl Driver for CassandraDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let c = tokio::time::timeout(CONNECT_TIMEOUT, open(params))
            .await
            .map_err(|_| anyhow!("the server did not answer in {} s", CONNECT_TIMEOUT.as_secs()))??;
        Ok(Box::new(c))
    }
}

fn builder(config: &ConnectionConfig, password: Option<&str>, contacts: &[String]) -> Result<SessionBuilder> {
    // Long statements end at the server's own timeouts or by a cancel.
    let profile = ExecutionProfile::builder().request_timeout(None).consistency(Consistency::LocalOne).build();
    let mut b = SessionBuilder::new()
        .known_nodes(contacts)
        .connection_timeout(NODE_TIMEOUT)
        .pool_size(PoolSize::PerHost(NonZeroUsize::MIN))
        .default_execution_profile_handle(profile.into_handle())
        .fetch_schema_metadata(false)
        .refresh_metadata_on_auto_schema_agreement(false)
        // That port is usually not reachable through NAT or a container.
        .disallow_shard_aware_port(true);
    if !config.user.is_empty() {
        b = b.user(&config.user, password.unwrap_or_default());
    }
    if let Some(datacenter) = config.option_str("datacenter") {
        b = b.prefer_datacenter(datacenter.trim().to_string());
    }
    if config.option_bool("tls").unwrap_or(false) {
        b = b.tls_context(Some(tls_config(config.option_bool("trustServerCertificate").unwrap_or(false), contacts)?));
    }
    Ok(b)
}

async fn open(params: &ConnectParams) -> Result<CassandraConnection> {
    let config = &params.config;
    let (contacts, keyspace) = contacts(&config.endpoint);
    let contact = first_reachable(&contacts).await?;
    let session = builder(config, params.password.as_deref(), &contacts)?
        .address_translator(Arc::new(ThroughContact(contact)))
        .build()
        .await
        .map_err(|e| session_error(&e))?;
    let mut c = CassandraConnection {
        session,
        read_only: config.option_bool("readOnly").unwrap_or(false),
        scylla: config.option_str("product") == Some("scylladb"),
    };
    c.ping().await?;
    if let Some(keyspace) = keyspace {
        let case_sensitive = keyspace.contains(|c: char| c.is_uppercase());
        c.session.use_keyspace(keyspace, case_sensitive).await.map_err(|e| keyspace_error(&e))?;
    }
    Ok(c)
}

struct CassandraConnection {
    session: Session,
    read_only: bool,
    scylla: bool,
}

type Cells = Vec<Option<CqlValue>>;

fn cell(row: &mut Cells, i: usize) -> String {
    row.get_mut(i).and_then(Option::take).map(|v| text(&v)).unwrap_or_default()
}

fn list(row: &mut Cells, i: usize) -> Vec<String> {
    match row.get_mut(i).and_then(Option::take) {
        Some(CqlValue::List(items) | CqlValue::Set(items)) => items.iter().map(text).collect(),
        _ => vec![],
    }
}

impl CassandraConnection {
    async fn query(&self, cql: &str, page: usize) -> Result<QueryPager> {
        // A line comment must end with a line break.
        let statement = Statement::new(format!("{cql}\n")).with_page_size(page as i32);
        self.session.query_iter(statement, &[]).await.map_err(|e| query_error(&e))
    }

    /// Rows of a metadata query.
    async fn rows(&self, cql: &str) -> Result<Vec<Cells>> {
        let mut rows = self.query(cql, PAGE_ROWS).await?.rows_stream::<Row>()?;
        let mut out = vec![];
        while let Some(row) = rows.next().await {
            out.push(row.map_err(|e| row_error(&e))?.columns);
        }
        Ok(out)
    }

    async fn run(&self, cql: &str, out: &ResultSet) -> Result<()> {
        let pager = self.query(cql, out.max_rows().clamp(1, PAGE_ROWS)).await?;
        let specs: Vec<ColSpec> =
            pager.column_specs().iter().map(|c| ColSpec { name: c.name().to_string(), db_type: cql_type(c.typ()), kind: kind_of(c.typ()) }).collect();
        // Nothing else: CQL does not say how many rows a write changed.
        if specs.is_empty() {
            return Ok(());
        }
        let mut rows = pager.rows_stream::<Row>()?;
        let mut writer = BatchWriter::new(out, &specs);
        let (mut count, mut bytes) = (0, 0);
        while let Some(row) = rows.next().await {
            let row = row.map_err(|e| row_error(&e))?;
            let values: Vec<Val> = row.columns.into_iter().zip(&specs).map(|(v, s)| value(v, s.kind)).collect();
            bytes += values.iter().map(|v| match v { Val::Text(s) => s.len(), Val::Bytes(b) => b.len(), _ => 8 }).sum::<usize>();
            count += 1;
            let mut more = writer.push_row(values);
            if bytes >= BATCH_BYTES || count == out.max_rows() {
                writer.flush();
                bytes = 0;
                more = !writer.is_full();
            }
            // Dropping the rows ends the paging.
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// Fields of the user types of `filter`'s keyspaces, by keyspace and name.
    async fn user_types(&self, filter: &str) -> Result<HashMap<(String, String), Vec<ColumnMeta>>> {
        let rows = self.rows(&format!("SELECT keyspace_name, type_name, field_names, field_types FROM system_schema.types WHERE {filter}")).await?;
        Ok(rows
            .into_iter()
            .map(|mut r| {
                let fields = list(&mut r, 2).into_iter().zip(list(&mut r, 3)).map(|(name, data_type)| column(name, data_type, true)).collect();
                ((cell(&mut r, 0), cell(&mut r, 1)), fields)
            })
            .collect())
    }

    async fn functions(&self, filter: &str) -> Result<Vec<(String, FunctionMeta)>> {
        let mut out = vec![];
        let functions = format!("SELECT keyspace_name, function_name, return_type, argument_types, argument_names FROM system_schema.functions WHERE {filter}");
        let aggregates = format!("SELECT keyspace_name, aggregate_name, return_type, argument_types FROM system_schema.aggregates WHERE {filter}");
        for cql in [functions, aggregates] {
            for mut r in self.rows(&cql).await? {
                let (types, names) = (list(&mut r, 3), list(&mut r, 4));
                let signature = types.iter().enumerate().map(|(i, t)| names.get(i).map_or(t.clone(), |n| format!("{n} {t}"))).collect::<Vec<_>>().join(", ");
                let f = FunctionMeta { name: cell(&mut r, 1), signature, return_type: Some(cell(&mut r, 2)), kind: FunctionKind::Function };
                out.push((cell(&mut r, 0), f));
            }
        }
        out.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        Ok(out)
    }

    /// CREATE TABLE from the catalog, for servers without DESCRIBE.
    async fn create_table(&mut self, schema: &str, table: &str) -> Result<String> {
        let rows = self
            .rows(&format!(
                "SELECT column_name, kind, position, type, clustering_order FROM system_schema.columns WHERE keyspace_name = {} AND table_name = {}",
                literal(schema),
                literal(table)
            ))
            .await?;
        if rows.is_empty() {
            bail!("{schema}.{table} does not exist");
        }
        let mut columns: Vec<KeyColumn> = rows.into_iter().map(|mut r| KeyColumn::read(&mut r, 0)).collect();
        columns.sort_by_key(KeyColumn::order);
        let names = |kind: &str| columns.iter().filter(|c| c.kind == kind).map(|c| qi(&c.name)).collect::<Vec<_>>();
        let mut lines: Vec<String> =
            columns.iter().map(|c| format!("    {} {}{}", qi(&c.name), c.data_type, if c.kind == "static" { " static" } else { "" })).collect();
        let key: Vec<String> = std::iter::once(format!("({})", names("partition_key").join(", "))).chain(names("clustering")).collect();
        lines.push(format!("    PRIMARY KEY ({})", key.join(", ")));
        let order = columns.iter().filter(|c| c.kind == "clustering").map(|c| format!("{} {}", qi(&c.name), c.clustering.to_uppercase())).collect::<Vec<_>>();
        let with = if order.is_empty() { String::new() } else { format!(" WITH CLUSTERING ORDER BY ({})", order.join(", ")) };
        Ok(format!("CREATE TABLE {}.{} (\n{}\n){with};", qi(schema), qi(table), lines.join(",\n")))
    }
}

fn column(name: String, data_type: String, nullable: bool) -> ColumnMeta {
    ColumnMeta { name, data_type, nullable, is_primary_key: false, default_value: None, description: None, foreign_key_to: None, fields: vec![] }
}

/// A row of `system_schema.columns`.
struct KeyColumn {
    name: String,
    kind: String,
    position: i64,
    data_type: String,
    clustering: String,
}

impl KeyColumn {
    /// From the cells `column_name, kind, position, type, clustering_order` at `at`.
    fn read(row: &mut Cells, at: usize) -> Self {
        Self {
            name: cell(row, at),
            kind: cell(row, at + 1),
            position: cell(row, at + 2).parse().unwrap_or(-1),
            data_type: cell(row, at + 3),
            clustering: cell(row, at + 4),
        }
    }

    fn in_key(&self) -> bool {
        matches!(self.kind.as_str(), "partition_key" | "clustering")
    }

    /// Partition key, clustering columns, then the others by name, which is
    /// how `SELECT *` returns them.
    fn order(&self) -> (u8, i64, String) {
        let group = match self.kind.as_str() {
            "partition_key" => 0,
            "clustering" => 1,
            "static" => 2,
            _ => 3,
        };
        (group, self.position, self.name.clone())
    }
}

#[async_trait]
impl Connection for CassandraConnection {
    async fn ping(&mut self) -> Result<()> {
        self.rows("SELECT release_version FROM system.local").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        if self.read_only {
            check_read_only(sql)?;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("query cancelled (CQL cannot stop a statement on the server: a write already sent may still be applied)"),
            r = self.run(sql, out) => r,
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self.rows("SELECT keyspace_name FROM system_schema.keyspaces").await?;
        let own = |k: &String| k == "system" || k.starts_with("system_") || self.scylla && k == "audit";
        let mut names: Vec<String> = rows.into_iter().map(|mut r| cell(&mut r, 0)).filter(|k| !own(k)).collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let names = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        if names.is_empty() {
            return Ok(vec![]);
        }
        // ScyllaDB's default limit of keys in one query.
        if names.len() > 100 {
            let mut out = vec![];
            for part in names.chunks(100) {
                out.extend(self.introspect(part).await?);
            }
            return Ok(out);
        }
        let filter = format!("keyspace_name IN ({})", names.iter().map(|s| literal(s)).collect::<Vec<_>>().join(", "));
        let tables = self.rows(&format!("SELECT keyspace_name, table_name, comment FROM system_schema.tables WHERE {filter}")).await?;
        let views = self.rows(&format!("SELECT keyspace_name, view_name, comment FROM system_schema.views WHERE {filter}")).await?;
        let columns = self
            .rows(&format!("SELECT keyspace_name, table_name, column_name, kind, position, type, clustering_order FROM system_schema.columns WHERE {filter}"))
            .await?;
        let indexes = self.rows(&format!("SELECT keyspace_name, index_name FROM system_schema.indexes WHERE {filter}")).await?;
        // ScyllaDB keeps each index in a view named after it.
        let index_views: std::collections::HashSet<(String, String)> =
            indexes.into_iter().map(|mut r| (cell(&mut r, 0), format!("{}_index", cell(&mut r, 1)))).collect();
        let types = self.user_types(&filter).await.unwrap_or_else(|e| {
            tracing::debug!("CQL user types not listed: {e:#}");
            HashMap::new()
        });

        let mut by_table: HashMap<(String, String), Vec<KeyColumn>> = HashMap::new();
        for mut r in columns {
            by_table.entry((cell(&mut r, 0), cell(&mut r, 1))).or_default().push(KeyColumn::read(&mut r, 2));
        }
        let mut out: Vec<SchemaMeta> = names.into_iter().map(|name| SchemaMeta { name, relations: vec![], functions: vec![] }).collect();
        let relations = tables.into_iter().map(|r| (r, RelationKind::Table)).chain(views.into_iter().map(|r| (r, RelationKind::View)));
        for (mut r, kind) in relations {
            let key = (cell(&mut r, 0), cell(&mut r, 1));
            if kind == RelationKind::View && index_views.contains(&key) {
                continue;
            }
            let Some(schema) = out.iter_mut().find(|s| s.name == key.0) else { continue };
            let mut columns = by_table.remove(&key).unwrap_or_default();
            columns.sort_by_key(KeyColumn::order);
            let primary: Vec<String> = columns.iter().filter(|c| c.in_key()).map(|c| c.name.clone()).collect();
            let columns = columns
                .into_iter()
                .map(|c| {
                    let plain = c.data_type.strip_prefix("frozen<").and_then(|t| t.strip_suffix('>')).unwrap_or(&c.data_type).trim_matches('"').to_string();
                    let (is_primary_key, fields) = (c.in_key(), types.get(&(key.0.clone(), plain)).cloned().unwrap_or_default());
                    ColumnMeta { is_primary_key, fields, ..column(c.name, c.data_type, !is_primary_key) }
                })
                .collect();
            let constraints = if primary.is_empty() { vec![] } else { vec![ConstraintMeta { name: "PRIMARY".into(), kind: ConstraintKind::Primary, columns: primary }] };
            schema.relations.push(RelationMeta { name: key.1, kind, description: Some(cell(&mut r, 2)).filter(|c| !c.is_empty()), columns, constraints, stats: None });
        }
        match self.functions(&filter).await {
            Ok(functions) => {
                for (keyspace, f) in functions {
                    if let Some(schema) = out.iter_mut().find(|s| s.name == keyspace) {
                        schema.functions.push(f);
                    }
                }
            }
            Err(e) => tracing::debug!("CQL functions not listed: {e:#}"),
        }
        for schema in &mut out {
            schema.relations.sort_by_key(|r| r.name.to_lowercase());
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let of_table = format!("keyspace_name = {} AND table_name = {}", literal(schema), literal(table));
        let columns = self.rows(&format!("SELECT column_name, kind, position, type, clustering_order FROM system_schema.columns WHERE {of_table}")).await?;
        let mut columns: Vec<KeyColumn> = columns.into_iter().map(|mut r| KeyColumn::read(&mut r, 0)).filter(KeyColumn::in_key).collect();
        columns.sort_by_key(KeyColumn::order);
        let mut out = vec![];
        if !columns.is_empty() {
            out.push(IndexMeta { name: "PRIMARY".into(), unique: true, primary: true, columns: columns.into_iter().map(|c| c.name).collect() });
        }
        for mut r in self.rows(&format!("SELECT index_name, options FROM system_schema.indexes WHERE {of_table}")).await? {
            let target = match r.get(1) {
                Some(Some(CqlValue::Map(options))) => options.iter().find(|(k, _)| text(k) == "target").map(|(_, v)| text(v)),
                _ => None,
            };
            out.push(IndexMeta { name: cell(&mut r, 0), unique: false, primary: false, columns: target.map(|t| index_columns(&t)).unwrap_or_default() });
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}", qi(schema), qi(name));
        let described = match kind {
            DefinitionKind::Table => self.rows(&format!("DESCRIBE TABLE {target}")).await,
            DefinitionKind::View => self.rows(&format!("DESCRIBE MATERIALIZED VIEW {target}")).await,
            DefinitionKind::Function => match self.rows(&format!("DESCRIBE FUNCTION {target}")).await {
                Ok(rows) => Ok(rows),
                Err(e) => self.rows(&format!("DESCRIBE AGGREGATE {target}")).await.map_err(|_| e),
            },
            DefinitionKind::Procedure => bail!("CQL has no procedures"),
        };
        match described {
            // keyspace_name, type, name, create_statement; a table brings its indexes along.
            Ok(rows) => Ok(rows.into_iter().map(|mut r| cell(&mut r, 3)).collect::<Vec<_>>().join("\n\n")),
            // Before Cassandra 4.0 DESCRIBE exists only in cqlsh.
            Err(_) if kind == DefinitionKind::Table => self.create_table(schema, name).await,
            Err(e) => Err(e),
        }
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("CQL has no execution plans (EXPLAIN)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::value::{CqlDate, CqlDecimal, CqlDuration, CqlTime, CqlTimestamp, CqlVarint};

    #[test]
    fn read_only_lets_only_select_through() {
        for ok in ["select 1", "-- a\n // b\r /* c; */ SELECT * FROM t WHERE a = 'x;''y' AND \"b;\" = $$;$$; ;"] {
            assert!(check_read_only(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-- select 1",
            "insert into t (a) values (1)",
            "select 1; truncate t",
            "// select\rtruncate t",
            "BEGIN BATCH DELETE FROM t WHERE a = 1; APPLY BATCH",
            "use ks",
            "select 'open",
            "/* select 1",
            "'select' 1",
        ] {
            assert!(check_read_only(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn numbers_keep_every_digit() {
        for n in [0i128, 1, -1, 127, 128, -128, -129, 999_999_999, 1_000_000_000, 123_456_789_012_345_678_901_234_567_890, i128::MIN, i128::MAX] {
            assert_eq!(integer(&n.to_be_bytes()), n.to_string());
        }
        assert_eq!(integer(&[0xff]), "-1");
        assert_eq!(integer(&[]), "0");
        let d = |n: i64, scale| decimal(&n.to_be_bytes(), scale);
        assert_eq!([d(150, 2), d(-5, 3), d(0, 2), d(12, 0), d(12, -3)], ["1.50", "-0.005", "0.00", "12", "12E3"]);
        assert_eq!(d(1, i32::MAX), "1E-2147483647", "a huge scale is not written out");
    }

    #[test]
    fn values_as_text() {
        assert_eq!(text(&CqlValue::Date(CqlDate(1 << 31))), "1970-01-01");
        assert_eq!(text(&CqlValue::Date(CqlDate(0))), "-2147483648 days from 1970-01-01");
        assert_eq!(text(&CqlValue::Time(CqlTime(3_723_500_000_000))), "01:02:03.5");
        assert_eq!(text(&CqlValue::Timestamp(CqlTimestamp(-1))), "1969-12-31 23:59:59.999+0000");
        assert_eq!(text(&CqlValue::Timestamp(CqlTimestamp(i64::MAX))), format!("{} ms from 1970-01-01", i64::MAX));
        assert_eq!(text(&CqlValue::Duration(CqlDuration { months: 14, days: 3, nanoseconds: 5_400_000_000_001 })), "1y2mo3d1h30m1ns");
        assert_eq!(duration(0, -1, 0), "-1d");
        let nested = CqlValue::Map(vec![(
            CqlValue::Int(1),
            CqlValue::UserDefinedType {
                keyspace: "k".into(),
                name: "u".into(),
                fields: vec![
                    ("a\"".into(), Some(CqlValue::Set(vec![CqlValue::Text("x\"y".into()), CqlValue::Blob(vec![1, 255])]))),
                    ("b".into(), None),
                    ("c".into(), Some(CqlValue::Tuple(vec![Some(CqlValue::Double(f64::NAN)), None, Some(CqlValue::Decimal(CqlDecimal::from_signed_be_bytes_and_exponent(vec![15], 1)))]))),
                    ("d".into(), Some(CqlValue::Varint(CqlVarint::from_signed_bytes_be(vec![0xff])))),
                ],
            },
        )]);
        let json = text(&nested);
        assert_eq!(json, r#"{"1":{"a\"":["x\"y","0x01ff"],"b":null,"c":["NaN",null,1.5],"d":-1}}"#);
        assert!(serde_json::from_str::<serde_json::Value>(&json).is_ok());
    }

    #[test]
    fn reads_addresses_and_index_targets() {
        assert_eq!(contacts("a, b:9142/Ks"), (vec!["a:9042".into(), "b:9142".into()], Some("Ks".into())));
        assert_eq!(contacts("[::1]"), (vec!["[::1]:9042".into()], None));
        assert_eq!(index_columns("city"), ["city"]);
        assert_eq!(index_columns("values(\"Ta\"\"gs\")"), ["Ta\"gs"]);
        assert_eq!(index_columns(r#"{"pk":["id"],"ck":["city"]}"#), ["id", "city"]);
    }

    #[test]
    fn verifies_with_the_authorities_of_the_system() {
        assert!(tls_config(false, &["db.example:9042".into()]).is_ok());
    }
}
