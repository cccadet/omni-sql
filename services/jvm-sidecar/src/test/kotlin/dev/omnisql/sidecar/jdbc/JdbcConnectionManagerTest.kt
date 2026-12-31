package dev.omnisql.sidecar.jdbc

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class JdbcConnectionManagerTest {
    // H2 é dependência só de teste (não vira parte do jar do sidecar) — usamos
    // seu próprio jar em disco (resolvido via classloader) como o ".jar
    // arbitrário" que um usuário apontaria na UI, validando o carregamento
    // dinâmico de ponta a ponta sem precisar de um jar fixture no repo.
    private val h2JarPath = Class.forName("org.h2.Driver").protectionDomain.codeSource.location.toURI().path

    @Test
    fun `connects via a dynamically loaded jar and runs a query`() {
        val connectionId = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(
            connectionId = connectionId,
            jarPath = h2JarPath,
            driverClassName = "org.h2.Driver",
            jdbcUrl = "jdbc:h2:mem:$connectionId;DB_CLOSE_DELAY=-1",
            user = "sa",
            password = "",
        )
        try {
            JdbcConnectionManager.execute(connectionId, "create table t (id int, name varchar(10))", 100)
            JdbcConnectionManager.execute(connectionId, "insert into t values (1, 'a'), (2, 'b')", 100)
            val result = JdbcConnectionManager.execute(connectionId, "select id, name from t order by id", 100)

            assertEquals(listOf("ID", "NAME"), result.columns.map { it.name })
            assertEquals(listOf(java.sql.Types.INTEGER, java.sql.Types.VARCHAR), result.columns.map { it.jdbcType })
            assertEquals(listOf(listOf(1, "a"), listOf(2, "b")), result.rows)
            assertTrue(result.done)
        } finally {
            JdbcConnectionManager.close(connectionId)
        }
    }

    @Test
    fun `pages a result and keeps the cursor until the last page`() {
        val connectionId = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(
            connectionId = connectionId,
            jarPath = h2JarPath,
            driverClassName = "org.h2.Driver",
            jdbcUrl = "jdbc:h2:mem:$connectionId;DB_CLOSE_DELAY=-1",
            user = "sa",
            password = "",
        )
        try {
            JdbcConnectionManager.execute(connectionId, "create table t (id int)", 100)
            JdbcConnectionManager.execute(connectionId, "insert into t values (1), (2), (3), (4), (5)", 100)
            val first = JdbcConnectionManager.execute(connectionId, "select id from t order by id", 2)
            assertEquals(listOf(listOf(1), listOf(2)), first.rows)
            assertFalse(first.done)
            val second = JdbcConnectionManager.fetch(connectionId, 2)
            assertEquals(listOf(listOf(3), listOf(4)), second.rows)
            assertFalse(second.done)
            val third = JdbcConnectionManager.fetch(connectionId, 2)
            assertEquals(listOf(listOf(5)), third.rows)
            assertTrue(third.done)
            assertFailsWith<JdbcConnectionManager.JdbcError> { JdbcConnectionManager.fetch(connectionId, 2) }
        } finally {
            JdbcConnectionManager.close(connectionId)
        }
    }

    @Test
    fun `cancel drops the open result`() {
        val connectionId = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(connectionId, h2JarPath, "org.h2.Driver", "jdbc:h2:mem:$connectionId;DB_CLOSE_DELAY=-1", "sa", "")
        try {
            val first = JdbcConnectionManager.execute(connectionId, "select x from system_range(1, 100)", 10)
            assertFalse(first.done)
            JdbcConnectionManager.cancel(connectionId)
            assertFailsWith<JdbcConnectionManager.JdbcError> { JdbcConnectionManager.fetch(connectionId, 10) }
            JdbcConnectionManager.ping(connectionId)
        } finally {
            JdbcConnectionManager.close(connectionId)
        }
    }

    private fun <T> withH2(block: (String) -> T): T {
        val id = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(id, h2JarPath, "org.h2.Driver", "jdbc:h2:mem:$id;DB_CLOSE_DELAY=-1", "sa", "")
        try {
            return block(id)
        } finally {
            JdbcConnectionManager.close(id)
        }
    }

    private fun count(id: String): Any? = JdbcConnectionManager.execute(id, "select count(*) from t", 10).rows[0][0]

    @Test
    fun `a transaction groups statements until commit or rollback`() =
        withH2 { id ->
            JdbcConnectionManager.execute(id, "create table t (n int)", 10)
            // Nothing is open: no error, nothing changes.
            JdbcConnectionManager.transaction(id, "commit")

            JdbcConnectionManager.transaction(id, "begin")
            JdbcConnectionManager.execute(id, "insert into t values (1)", 10)
            JdbcConnectionManager.transaction(id, "rollback")
            assertEquals(0L, count(id))

            JdbcConnectionManager.transaction(id, "begin")
            JdbcConnectionManager.execute(id, "insert into t values (1)", 10)
            JdbcConnectionManager.transaction(id, "commit")
            // Autocommit is on again: there is nothing left to roll back.
            JdbcConnectionManager.execute(id, "insert into t values (2)", 10)
            JdbcConnectionManager.transaction(id, "rollback")
            assertEquals(2L, count(id))
        }

    @Test
    fun `closing a connection rolls its transaction back`() =
        withH2 { id ->
            JdbcConnectionManager.execute(id, "create table t (n int)", 10)
            val other = "$id-other"
            JdbcConnectionManager.connect(other, h2JarPath, "org.h2.Driver", "jdbc:h2:mem:$id", "sa", "")
            JdbcConnectionManager.transaction(other, "begin")
            JdbcConnectionManager.execute(other, "insert into t values (1)", 10)
            JdbcConnectionManager.close(other)
            assertEquals(0L, count(id))
        }

    @Test
    fun `release closes the open result and keeps the connection`() =
        withH2 { id ->
            assertFalse(JdbcConnectionManager.execute(id, "select x from system_range(1, 100)", 10).done)
            JdbcConnectionManager.release(id)
            assertFailsWith<JdbcConnectionManager.JdbcError> { JdbcConnectionManager.fetch(id, 10) }
            JdbcConnectionManager.release(id)
            JdbcConnectionManager.ping(id)
        }

    @Test
    fun `wide rows end a page early`() =
        withH2 { id ->
            val sql = "select repeat('x', 1000000) from system_range(1, 20)"
            var page = JdbcConnectionManager.execute(id, sql, 1000)
            assertFalse(page.done)
            assertTrue(page.rows.size < 20)
            var rows = page.rows.size
            while (!page.done) {
                page = JdbcConnectionManager.fetch(id, 1000)
                rows += page.rows.size
            }
            assertEquals(20, rows)
        }

    @Test
    fun `XML and numbers JSON lacks are sent as text`() {
        java.sql.DriverManager.getConnection("jdbc:h2:mem:xml", "sa", "").use { connection ->
            val xml = connection.createSQLXML().apply { string = "<a>ação</a>" }
            assertEquals("<a>ação</a>", JdbcConnectionManager.toJsonValue(xml))
        }
        withH2 { id ->
            val row = JdbcConnectionManager.execute(id, "select cast('NaN' as double precision), cast('-Infinity' as real)", 10).rows[0]
            assertEquals(listOf<Any?>("NaN", "-Infinity"), row)
        }
    }

    @Test
    fun `reads the certificate a TLS server presents`() {
        val folder = java.nio.file.Files.createTempDirectory("omni-sql-tls").toFile()
        val store = java.io.File(folder, "server.p12")
        val keytool = java.io.File(System.getProperty("java.home"), "bin/keytool").path
        val made =
            ProcessBuilder(
                keytool, "-genkeypair", "-alias", "s", "-keyalg", "RSA", "-dname", "CN=self-signed", "-storetype", "PKCS12",
                "-keystore", store.path, "-storepass", "changeit",
            ).redirectErrorStream(true).redirectOutput(ProcessBuilder.Redirect.DISCARD).start().waitFor()
        assertEquals(0, made)
        try {
            val keys = java.security.KeyStore.getInstance("PKCS12").apply { store.inputStream().use { load(it, "changeit".toCharArray()) } }
            val managers =
                javax.net.ssl.KeyManagerFactory.getInstance(javax.net.ssl.KeyManagerFactory.getDefaultAlgorithm())
                    .apply { init(keys, "changeit".toCharArray()) }.keyManagers
            val context = javax.net.ssl.SSLContext.getInstance("TLS").apply { init(managers, null, null) }
            context.serverSocketFactory.createServerSocket(0, 1, java.net.InetAddress.getLoopbackAddress()).use { server ->
                val answering = Thread { runCatching { server.accept().use { it.getInputStream().read() } } }.apply { isDaemon = true; start() }
                val pem = JdbcConnectionManager.serverCertificate(server.inetAddress.hostAddress, server.localPort)
                val read =
                    pem.inputStream().use { java.security.cert.CertificateFactory.getInstance("X.509").generateCertificate(it) }
                assertEquals(keys.getCertificate("s"), read)
                pem.delete()
                answering.join(5000)
            }
        } finally {
            folder.deleteRecursively()
        }
    }

    @Test
    fun `introspect discovers schema, table and columns via DatabaseMetaData`() {
        val connectionId = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(
            connectionId = connectionId,
            jarPath = h2JarPath,
            driverClassName = "org.h2.Driver",
            jdbcUrl = "jdbc:h2:mem:$connectionId;DB_CLOSE_DELAY=-1",
            user = "sa",
            password = "",
        )
        try {
            JdbcConnectionManager.execute(
                connectionId,
                "create table customer (cust_num int primary key, name varchar(50) not null)",
                100,
            )

            // H2 também expõe INFORMATION_SCHEMA (às vezes mais de um schema de sistema,
            // depende da versão) — só o PUBLIC (schema do usuário) interessa aqui.
            assertTrue("PUBLIC" in JdbcConnectionManager.schemaNames(connectionId))

            val schemas = JdbcConnectionManager.introspect(connectionId, schemaFilter = listOf("PUBLIC"))
            assertEquals(listOf("PUBLIC"), schemas.map { it.name })
            val table = schemas.single().tables.single { it.name == "CUSTOMER" }
            assertEquals("table", table.kind)
            val columnsByName = table.columns.associateBy { it.name }
            assertEquals(true, columnsByName.getValue("CUST_NUM").isPrimaryKey)
            assertEquals(false, columnsByName.getValue("NAME").isPrimaryKey)
            assertEquals(false, columnsByName.getValue("NAME").nullable)
        } finally {
            JdbcConnectionManager.close(connectionId)
        }
    }

    @Test
    fun `introspect filters schemas via schemaFilter`() {
        val connectionId = "test-${System.nanoTime()}"
        JdbcConnectionManager.connect(
            connectionId = connectionId,
            jarPath = h2JarPath,
            driverClassName = "org.h2.Driver",
            jdbcUrl = "jdbc:h2:mem:$connectionId;DB_CLOSE_DELAY=-1",
            user = "sa",
            password = "",
        )
        try {
            val schemas = JdbcConnectionManager.introspect(connectionId, schemaFilter = listOf("no-such-schema"))
            assertEquals(emptyList(), schemas)
        } finally {
            JdbcConnectionManager.close(connectionId)
        }
    }

    @Test
    fun `unknown driver class raises a driver-missing error`() {
        val error =
            assertFailsWith<JdbcConnectionManager.JdbcError> {
                JdbcConnectionManager.connect(
                    connectionId = "test-bad-driver",
                    jarPath = h2JarPath,
                    driverClassName = "com.example.NoSuchDriver",
                    jdbcUrl = "jdbc:h2:mem:x",
                    user = null,
                    password = null,
                )
            }
        assertEquals("driver-missing", error.causeTag)
        assertEquals(0, JdbcConnectionManager.openHandleCount())
    }

    @Test
    fun `missing jar file raises a driver-missing error`() {
        val error =
            assertFailsWith<JdbcConnectionManager.JdbcError> {
                JdbcConnectionManager.connect(
                    connectionId = "test-bad-jar",
                    jarPath = "/no/such/driver.jar",
                    driverClassName = "org.h2.Driver",
                    jdbcUrl = "jdbc:h2:mem:x",
                    user = null,
                    password = null,
                )
            }
        assertEquals("driver-missing", error.causeTag)
    }

    @Test
    fun `invalid page sizes are rejected before JDBC execution`() {
        assertFailsWith<JdbcConnectionManager.JdbcError> {
            JdbcConnectionManager.execute("not-open", "select 1", 0)
        }.also { assertEquals("invalid-request", it.causeTag) }
        assertFailsWith<JdbcConnectionManager.JdbcError> {
            JdbcConnectionManager.execute("not-open", "select 1", JdbcConnectionManager.MAX_PAGE_ROWS + 1)
        }.also { assertEquals("invalid-request", it.causeTag) }
    }

    @Test
    fun `close and closeAll are idempotent and release all handles`() {
        val first = "test-${System.nanoTime()}"
        val second = "$first-2"
        listOf(first, second).forEach { id ->
            JdbcConnectionManager.connect(id, h2JarPath, "org.h2.Driver", "jdbc:h2:mem:$id", "sa", "")
        }
        assertEquals(2, JdbcConnectionManager.openHandleCount())

        JdbcConnectionManager.close(first)
        JdbcConnectionManager.close(first)
        JdbcConnectionManager.closeAll()
        JdbcConnectionManager.closeAll()
        assertEquals(0, JdbcConnectionManager.openHandleCount())
    }
}
