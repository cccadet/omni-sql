// Spike 2a: Microsoft mssql-rs / mssql-tds against SQL Server 2022 (docker/test-dbs).
// Checks: TLS session, wire streaming of a large result, cooperative cancel
// (ATTENTION) of a long batch, and "read N rows then stop" on a big result,
// with the connection still usable afterwards.
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use mssql_rs::{AuthMethod, Client, Config};
use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet};
use mssql_tds::core::CancelHandle;
use tokio_util::sync::CancellationToken;

const BIG: &str = "SELECT TOP 1000000 a.object_id AS a, b.object_id AS b, a.name \
                   FROM sys.all_objects a CROSS JOIN sys.all_objects b";

async fn connect() -> Client {
    let mut cfg = Config::new();
    cfg.host("127.0.0.1")
        .port(1433)
        .database("master")
        .authentication(AuthMethod::sql_server("sa", "Omni!2024"))
        .trust_cert();
    Client::connect(&cfg).await.expect("connect")
}

async fn scalar(c: &mut Client, sql: &str) -> String {
    let rows = c.simple_query(sql).await.expect(sql).into_first_result();
    format!("{:?}", rows.first().map(|r| r.get::<&str, _>(0).map(str::to_owned)))
}

#[tokio::main]
async fn main() {
    let mut c = connect().await;
    println!("version: {}", scalar(&mut c, "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(64))").await);
    println!(
        "encrypt_option for this session: {}",
        scalar(&mut c, "SELECT CAST(encrypt_option AS nvarchar(10)) FROM sys.dm_exec_connections WHERE session_id = @@SPID").await
    );

    // 1. Wire streaming of 1M rows.
    let t = Instant::now();
    let mut n = 0u64;
    {
        let mut s = c.simple_query_streamed(BIG);
        while let Some(row) = s.next().await {
            row.expect("row");
            n += 1;
        }
    }
    println!("streamed {n} rows in {:?}", t.elapsed());

    // 2. Cooperative cancel of a long-running batch.
    let token = CancellationToken::new();
    let handle = CancelHandle::from(token.clone());
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        token.cancel();
    });
    let t = Instant::now();
    let opts = ExecuteOptions { cancel: Some(&handle), ..ExecuteOptions::new() };
    let res = c
        .inner_mut()
        .execute("WAITFOR DELAY '00:00:30'; SELECT 1".to_string(), opts)
        .await;
    canceller.await.unwrap();
    println!(
        "cancel WAITFOR 30s: returned after {:?}, ok={} err={:?}, dead={}",
        t.elapsed(),
        res.is_ok(),
        res.err().map(|e| e.to_string()),
        c.is_connection_dead()
    );
    let _ = c.inner_mut().close_query().await;
    println!("after cancel, SELECT 42 -> {}", scalar(&mut c, "SELECT CAST(42 AS nvarchar(5))").await);

    // 3. Read the first 1000 rows of a huge result, then cancel the rest.
    let token = CancellationToken::new();
    let handle = CancelHandle::from(token.clone());
    let t = Instant::now();
    let opts = ExecuteOptions { cancel: Some(&handle), ..ExecuteOptions::new() };
    let big = BIG.replace("TOP 1000000", "TOP 100000000");
    c.inner_mut().execute(big, opts).await.expect("execute big");
    let mut got = 0;
    while got < 1000 {
        match c.inner_mut().next_row().await.expect("row") {
            Some(_) => got += 1,
            None => break,
        }
    }
    token.cancel();
    let drain = c.inner_mut().next_row().await;
    let close = c.inner_mut().close_query().await;
    println!(
        "first {got} rows then cancel: {:?}, next_row after cancel={:?}, close={:?}, dead={}",
        t.elapsed(),
        drain.as_ref().map(|r| r.is_some()).map_err(|e| e.to_string()),
        close.map_err(|e| e.to_string()),
        c.is_connection_dead()
    );
    println!("after partial read, SELECT 7 -> {}", scalar(&mut c, "SELECT CAST(7 AS nvarchar(5))").await);

    // 4. Server side: no request left running for our session.
    println!(
        "requests still running from other sessions' view: {}",
        scalar(&mut c, "SELECT CAST(COUNT(*) AS nvarchar(5)) FROM sys.dm_exec_requests WHERE session_id <> @@SPID AND session_id > 50").await
    );
}
