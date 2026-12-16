package dev.omnisql.sidecar.jdbc

import java.io.File
import java.net.URLClassLoader
import java.sql.Connection
import java.sql.DatabaseMetaData
import java.sql.Driver
import java.sql.ResultSet
import java.sql.ResultSetMetaData
import java.sql.SQLException
import java.sql.Statement
import java.util.Properties
import java.util.concurrent.ConcurrentHashMap

/** A result column: label, the driver's type name, its `java.sql.Types` code, precision and scale. */
data class QueryResultColumn(
    val name: String,
    val dataType: String,
    val jdbcType: Int,
    val precision: Int,
    val scale: Int,
    val nullable: Boolean,
)

/**
 * One page of a statement's result. A statement without rows has no columns
 * and reports `rowsAffected`. `done` is false while the cursor stays open for
 * [JdbcConnectionManager.fetch].
 */
data class Page(
    val columns: List<QueryResultColumn>,
    val rows: List<List<Any?>>,
    val done: Boolean,
    val rowsAffected: Int?,
)

/** Without `foreignKeyTo`/`defaultValue`: `getImportedKeys` is unreliable across arbitrary JDBC drivers. */
data class JdbcColumn(
    val name: String,
    val description: String?,
    val dataType: String,
    val nullable: Boolean,
    val ordinalPosition: Int,
    val isPrimaryKey: Boolean,
)

data class JdbcTable(val name: String, val kind: String, val description: String?, val columns: List<JdbcColumn>)

data class JdbcSchema(val name: String, val tables: List<JdbcTable>)

/**
 * Generic JDBC: loads the driver from the `.jar` the user points at with a
 * `URLClassLoader` and talks to it through `java.sql.Driver` directly.
 * `DriverManager` only sees drivers of the caller's class loader, so a jar
 * loaded at run time would never show up there.
 *
 * Connections are keyed by an id the app chooses. The app runs one statement
 * at a time per connection; requests for different connections run in
 * parallel, so the maps are concurrent. A result is read page by page
 * ([execute], then [fetch]): the app asks for the next page only when it has
 * room for it, so a slow reader slows the database down instead of buffering.
 */
object JdbcConnectionManager {
    const val MAX_PAGE_ROWS = 10_000

    class JdbcError(val causeTag: String, message: String, val sqlState: String? = null) : Exception(message)

    private class Cursor(val statement: Statement, val resultSet: ResultSet, val columnCount: Int)

    private class Handle(val connection: Connection, val classLoader: URLClassLoader) {
        @Volatile var statement: Statement? = null
        @Volatile var cursor: Cursor? = null
    }

    private val connections = ConcurrentHashMap<String, Handle>()

    fun connect(
        connectionId: String,
        jarPath: String,
        driverClassName: String,
        jdbcUrl: String,
        user: String?,
        password: String?,
    ) {
        val jarFile = File(jarPath)
        if (!jarFile.isFile) {
            throw JdbcError("driver-missing", "jar not found: $jarPath")
        }
        val classLoader = URLClassLoader(arrayOf(jarFile.toURI().toURL()), javaClass.classLoader)
        var connection: Connection? = null
        var committed = false
        try {
            val driver =
                try {
                    Class.forName(driverClassName, true, classLoader).getDeclaredConstructor().newInstance() as Driver
                } catch (e: ReflectiveOperationException) {
                    throw JdbcError("driver-missing", "could not load driver class $driverClassName from $jarPath: ${e.message}")
                } catch (e: ClassCastException) {
                    throw JdbcError("driver-missing", "$driverClassName does not implement java.sql.Driver")
                }
            val props = Properties()
            user?.let { props.setProperty("user", it) }
            password?.let { props.setProperty("password", it) }
            connection =
                try {
                    driver.connect(jdbcUrl, props) ?: throw JdbcError("unsupported", "driver rejected URL: $jdbcUrl")
                } catch (e: SQLException) {
                    throw toJdbcError(e)
                }
            connections.remove(connectionId)?.let { closeQuietly(it) }
            connections[connectionId] = Handle(connection ?: error("driver returned no connection"), classLoader)
            committed = true
        } catch (e: Throwable) {
            if (!committed) {
                closeConnectionQuietly(connection)
                closeClassLoaderQuietly(classLoader)
            }
            throw e
        }
    }

    fun ping(connectionId: String) {
        val handle = handle(connectionId)
        val valid =
            try {
                handle.connection.isValid(10)
            } catch (e: SQLException) {
                throw toJdbcError(e)
            }
        if (!valid) throw JdbcError("network", "the JDBC connection is no longer valid")
    }

    fun close(connectionId: String) {
        connections.remove(connectionId)?.let { handle ->
            runCatching { handle.statement?.cancel() }
            closeQuietly(handle)
        }
    }

    /** Stops the running statement and drops its open result, if any. */
    fun cancel(connectionId: String) {
        val handle = connections[connectionId] ?: return
        try {
            handle.statement?.cancel()
        } catch (e: SQLException) {
            throw toJdbcError(e)
        } finally {
            closeCursor(handle)
        }
    }

    /** Closes every live JDBC resource; safe to call repeatedly during shutdown. */
    fun closeAll() {
        val handles = connections.values.toList()
        connections.clear()
        handles.forEach(::closeQuietly)
    }

    fun openHandleCount(): Int = connections.size

    /** Schema names, without tables or columns. */
    fun schemaNames(connectionId: String): List<String> {
        val handle = handle(connectionId)
        try {
            return discoverSchemas(handle.connection.metaData)
        } catch (e: SQLException) {
            throw toJdbcError(e)
        }
    }

    /** Introspection through `DatabaseMetaData`: generic across drivers, including those without `information_schema` (Progress OpenEdge). */
    fun introspect(connectionId: String, schemaFilter: List<String>?): List<JdbcSchema> {
        val handle = handle(connectionId)
        try {
            val meta = handle.connection.metaData
            val allow = schemaFilter?.takeIf { it.isNotEmpty() }?.toSet()
            return discoverSchemas(meta)
                .filter { allow == null || it in allow }
                .map { schema -> JdbcSchema(schema, tablesForSchema(handle.connection, meta, schema)) }
        } catch (e: SQLException) {
            throw toJdbcError(e)
        }
    }

    /** Drivers that only have catalogs get one bucket, and `schemaPattern = null` in later metadata calls. */
    private const val DEFAULT_SCHEMA = "default"

    private fun discoverSchemas(meta: DatabaseMetaData): List<String> {
        val names = mutableListOf<String>()
        // Generic drivers differ here: some return a null TABLE_SCHEM (catalogs
        // only), others do not support getSchemas() but do support
        // getTables/getColumns. Neither should stop the whole introspection.
        runCatching {
            meta.schemas.use { rs ->
                while (rs.next()) {
                    rs.getString("TABLE_SCHEM")
                        ?.trim()
                        ?.takeIf { it.isNotEmpty() }
                        ?.let(names::add)
                }
            }
        }
        return names.ifEmpty { listOf(DEFAULT_SCHEMA) }
    }

    private fun tablesForSchema(connection: Connection, meta: DatabaseMetaData, schema: String): List<JdbcTable> {
        if (runCatching { meta.driverName }.getOrDefault("").contains("openedge", ignoreCase = true)) {
            return openEdgeTablesForSchema(connection, schema)
        }
        val schemaPattern = if (schema == DEFAULT_SCHEMA) null else schema
        data class TableMetadata(val name: String, val kind: String, val description: String?)
        val tables = mutableListOf<TableMetadata>()
        meta.getTables(null, schemaPattern, "%", arrayOf("TABLE", "VIEW")).use { rs ->
            while (rs.next()) {
                val kind = if (rs.getString("TABLE_TYPE") == "VIEW") "view" else "table"
                tables.add(TableMetadata(rs.getString("TABLE_NAME"), kind, rs.getString("REMARKS")?.trim()?.ifEmpty { null }))
            }
        }
        return tables.map { JdbcTable(it.name, it.kind, it.description, columnsForTable(meta, schemaPattern, it.name)) }
    }

    private fun openEdgeTablesForSchema(connection: Connection, schema: String): List<JdbcTable> {
        val sql =
            """
            SELECT t.tbl, t.tbltype, c.col, c.coltype, c.nullflag, c.id
            FROM SYSPROGRESS.SYSTABLES t
            JOIN SYSPROGRESS.SYSCOLUMNS c ON c.owner = t.owner AND c.tbl = t.tbl
            WHERE t.owner = ? AND t.tbltype IN ('T', 'V')
            ORDER BY t.tbl, c.id
            """.trimIndent()
        val tables = linkedMapOf<String, Pair<String, MutableList<JdbcColumn>>>()
        connection.prepareStatement(sql).use { statement ->
            statement.setString(1, schema)
            statement.executeQuery().use { rs ->
                while (rs.next()) {
                    val tableName = rs.getString("tbl")
                    val table =
                        tables.getOrPut(tableName) {
                            val kind = if (rs.getString("tbltype").equals("V", ignoreCase = true)) "view" else "table"
                            kind to mutableListOf()
                        }
                    table.second.add(
                        JdbcColumn(
                            name = rs.getString("col"),
                            description = null,
                            dataType = rs.getString("coltype") ?: "unknown",
                            nullable = rs.getString("nullflag").equals("Y", ignoreCase = true),
                            ordinalPosition = rs.getInt("id"),
                            isPrimaryKey = false,
                        ),
                    )
                }
            }
        }
        if (System.getenv("OMNI_SQL_DEBUG_JDBC") == "1") {
            System.err.println("[omni-sql] JDBC OpenEdge catalog schema=$schema tables=${tables.size}")
        }
        return tables.map { (name, value) -> JdbcTable(name, value.first, null, value.second) }
    }

    private fun columnsForTable(meta: DatabaseMetaData, schemaPattern: String?, table: String): List<JdbcColumn> {
        // Not every driver supports getPrimaryKeys (ODBC bridges, for one): it
        // only loses the PK flag, never the introspection.
        val pkNames =
            runCatching {
                val names = mutableSetOf<String>()
                meta.getPrimaryKeys(null, schemaPattern, table).use { rs -> while (rs.next()) names.add(rs.getString("COLUMN_NAME")) }
                names
            }.getOrDefault(emptySet())
        val columns = mutableListOf<JdbcColumn>()
        meta.getColumns(null, schemaPattern, table, "%").use { rs ->
            while (rs.next()) {
                val name = rs.getString("COLUMN_NAME")
                columns.add(
                    JdbcColumn(
                        name = name,
                        description = rs.getString("REMARKS")?.trim()?.ifEmpty { null },
                        dataType = rs.getString("TYPE_NAME") ?: "unknown",
                        nullable = rs.getInt("NULLABLE") != DatabaseMetaData.columnNoNulls,
                        ordinalPosition = rs.getInt("ORDINAL_POSITION"),
                        isPrimaryKey = name in pkNames,
                    ),
                )
            }
        }
        return columns
    }

    /** Runs [sql] and returns its first page; a result with more rows keeps its cursor open for [fetch]. */
    fun execute(connectionId: String, sql: String, pageRows: Int): Page {
        requirePageRows(pageRows)
        val handle = handle(connectionId)
        closeCursor(handle)
        val statement =
            try {
                handle.connection.createStatement()
            } catch (e: SQLException) {
                throw toJdbcError(e)
            }
        handle.statement = statement
        var keep = false
        try {
            // Best effort: some drivers reject or ignore a fetch size.
            runCatching { statement.fetchSize = pageRows }
            if (!statement.execute(sql)) {
                return Page(emptyList(), emptyList(), true, statement.updateCount)
            }
            val resultSet = statement.resultSet
            val meta = resultSet.metaData
            val columns =
                (1..meta.columnCount).map { i ->
                    QueryResultColumn(
                        name = meta.getColumnLabel(i),
                        dataType = meta.getColumnTypeName(i) ?: "unknown",
                        jdbcType = meta.getColumnType(i),
                        precision = runCatching { meta.getPrecision(i) }.getOrDefault(0),
                        scale = runCatching { meta.getScale(i) }.getOrDefault(0),
                        nullable = meta.isNullable(i) != ResultSetMetaData.columnNoNulls,
                    )
                }
            val cursor = Cursor(statement, resultSet, meta.columnCount)
            val (rows, done) = readPage(cursor, pageRows)
            if (!done) {
                handle.cursor = cursor
                keep = true
            }
            return Page(columns, rows, done, null)
        } catch (e: SQLException) {
            throw toJdbcError(e)
        } finally {
            if (!keep) {
                runCatching { statement.close() }
                handle.statement = null
            }
        }
    }

    /** The next page of the open result. */
    fun fetch(connectionId: String, pageRows: Int): Page {
        requirePageRows(pageRows)
        val handle = handle(connectionId)
        val cursor = handle.cursor ?: throw JdbcError("invalid-request", "no open result on $connectionId")
        try {
            val (rows, done) = readPage(cursor, pageRows)
            if (done) closeCursor(handle)
            return Page(emptyList(), rows, done, null)
        } catch (e: SQLException) {
            closeCursor(handle)
            throw toJdbcError(e)
        }
    }

    private fun readPage(cursor: Cursor, pageRows: Int): Pair<List<List<Any?>>, Boolean> {
        val rows = ArrayList<List<Any?>>(minOf(pageRows, 1024))
        while (rows.size < pageRows) {
            if (!cursor.resultSet.next()) return rows to true
            rows.add((1..cursor.columnCount).map { i -> toJsonValue(cursor.resultSet.getObject(i)) })
        }
        return rows to false
    }

    private fun closeCursor(handle: Handle) {
        handle.cursor?.let { cursor ->
            runCatching { cursor.resultSet.close() }
            runCatching { cursor.statement.close() }
        }
        handle.cursor = null
        handle.statement = null
    }

    fun requirePageRows(rows: Int) {
        if (rows <= 0 || rows > MAX_PAGE_ROWS) {
            throw JdbcError("invalid-request", "page size must be between 1 and $MAX_PAGE_ROWS")
        }
    }

    private fun handle(connectionId: String): Handle =
        connections[connectionId] ?: throw JdbcError("unsupported", "no open connection: $connectionId")

    /** Exact numbers as text; bytes as base64; dates and other objects as their text. */
    private fun toJsonValue(value: Any?): Any? =
        when (value) {
            is java.math.BigDecimal -> value.toPlainString()
            is java.math.BigInteger -> value.toString()
            null, is Number, is Boolean, is String -> value
            is ByteArray -> java.util.Base64.getEncoder().encodeToString(value)
            is java.sql.Blob -> java.util.Base64.getEncoder().encodeToString(value.getBytes(1, value.length().toInt()))
            is java.sql.Clob -> value.getSubString(1, value.length().toInt())
            else -> value.toString()
        }

    private fun toJdbcError(e: SQLException): JdbcError {
        val causeTag =
            when {
                e.sqlState?.startsWith("08") == true -> "network"
                e.sqlState?.startsWith("28") == true -> "credentials"
                e.sqlState?.startsWith("42") == true -> "syntax"
                else -> "unknown"
            }
        return JdbcError(causeTag, e.message ?: "SQL error", e.sqlState)
    }

    private fun closeQuietly(handle: Handle) {
        closeCursor(handle)
        closeConnectionQuietly(handle.connection)
        closeClassLoaderQuietly(handle.classLoader)
    }

    private fun closeConnectionQuietly(connection: Connection?) {
        try {
            connection?.close()
        } catch (_: Throwable) {
        }
    }

    private fun closeClassLoaderQuietly(classLoader: URLClassLoader) {
        try {
            classLoader.close()
        } catch (_: Throwable) {
        }
    }
}
