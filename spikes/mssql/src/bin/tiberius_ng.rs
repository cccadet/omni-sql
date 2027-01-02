// Spike 2b: tiberius-ng (community fork) against SQL Server 2022, TLS on.
// Only checks connect + TLS + streaming; tiberius has no native cancel API
// (dropping the future is the only option).
use std::time::Instant;

use futures_util::TryStreamExt;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, QueryItem};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

#[tokio::main]
async fn main() {
    let mut cfg = Config::new();
    cfg.host("127.0.0.1");
    cfg.port(1433);
    cfg.authentication(AuthMethod::sql_server("sa", "Omni!2024"));
    cfg.encryption(EncryptionLevel::Required);
    cfg.trust_cert();
    let tcp = TcpStream::connect(cfg.get_addr()).await.expect("tcp");
    tcp.set_nodelay(true).unwrap();
    let mut client = Client::connect(cfg, tcp.compat_write()).await.expect("connect");
    let row = client
        .simple_query("SELECT CAST(encrypt_option AS nvarchar(10)) FROM sys.dm_exec_connections WHERE session_id = @@SPID")
        .await.unwrap().into_row().await.unwrap().unwrap();
    println!("tiberius-ng encrypt_option: {:?}", row.get::<&str, _>(0));
    let t = Instant::now();
    let mut stream = client
        .simple_query("SELECT TOP 1000000 a.object_id AS a, b.object_id AS b, a.name FROM sys.all_objects a CROSS JOIN sys.all_objects b")
        .await.unwrap();
    let mut n = 0u64;
    while let Some(item) = stream.try_next().await.unwrap() {
        if let QueryItem::Row(_) = item { n += 1; }
    }
    println!("tiberius-ng streamed {n} rows in {:?}", t.elapsed());
}
