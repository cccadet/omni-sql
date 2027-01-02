package dev.omnisql.sidecar

import dev.omnisql.sidecar.jdbc.JdbcConnectionManager
import dev.omnisql.sidecar.jdbc.Page
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedReader
import java.io.InputStreamReader
import java.io.OutputStream
import java.io.PrintStream
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/**
 * JDBC for omni-sql, spoken over stdin/stdout: one JSON object per line each
 * way. The app starts this process when a JDBC connection is first used.
 *
 * Request:  `{"id": 7, "op": "execute", "connectionId": "…", …}`
 * Response: `{"id": 7, "ok": true, …}` or
 *           `{"id": 7, "ok": false, "causeTag": "…", "message": "…", "sqlState": …}`
 *
 * Requests run on a thread pool, so a cancel reaches a running statement.
 * stdout carries only responses: anything a driver prints goes to stderr.
 * End of stdin closes every connection and exits.
 */
fun main() {
    val protocol = System.out
    // Drivers that print to System.out must not corrupt the protocol.
    System.setOut(PrintStream(System.err, true, Charsets.UTF_8))
    serve(BufferedReader(InputStreamReader(System.`in`, Charsets.UTF_8)), protocol)
}

internal fun serve(input: BufferedReader, output: OutputStream) {
    val writer = output.bufferedWriter(Charsets.UTF_8)
    val pool = Executors.newCachedThreadPool { runnable -> Thread(runnable, "omni-jdbc").apply { isDaemon = true } }
    fun respond(json: JSONObject) {
        synchronized(writer) {
            writer.write(json.toString())
            writer.newLine()
            writer.flush()
        }
    }
    try {
        while (true) {
            val line = input.readLine() ?: break
            if (line.isBlank()) continue
            val request =
                try {
                    JSONObject(line)
                } catch (e: Exception) {
                    respond(JSONObject().put("id", JSONObject.NULL).put("ok", false).put("causeTag", "invalid-request").put("message", "invalid JSON request"))
                    continue
                }
            pool.execute {
                try {
                    respond(handle(request))
                } catch (e: Throwable) {
                    // Every request gets an answer, even without memory for its result.
                    respond(failure(request.opt("id") ?: JSONObject.NULL, e))
                }
            }
        }
    } finally {
        // Answer what is still running, then release every connection.
        pool.shutdown()
        if (!pool.awaitTermination(30, TimeUnit.SECONDS)) pool.shutdownNow()
        JdbcConnectionManager.closeAll()
    }
}

internal fun handle(request: JSONObject): JSONObject {
    val id = request.opt("id") ?: JSONObject.NULL
    return try {
        val result = dispatch(request)
        result.put("id", id).put("ok", true)
    } catch (e: JdbcConnectionManager.JdbcError) {
        JSONObject()
            .put("id", id)
            .put("ok", false)
            .put("causeTag", e.causeTag)
            .put("message", e.message)
            .put("sqlState", e.sqlState ?: JSONObject.NULL)
    } catch (e: Throwable) {
        // A driver's jar may also fail to load, or a value not fit in memory.
        failure(id, e)
    }
}

private fun failure(id: Any, e: Throwable): JSONObject {
    val message = if (e is Exception && e.message != null) e.message else e.toString()
    return JSONObject().put("id", id).put("ok", false).put("causeTag", "unknown").put("message", message)
}

private fun dispatch(request: JSONObject): JSONObject {
    val connectionId = request.optString("connectionId")
    return when (val op = request.optString("op")) {
        "connect" -> {
            val properties = request.optJSONObject("properties")?.let { p -> p.keySet().associateWith { p.getString(it) } }.orEmpty()
            val certificate =
                request.optJSONObject("trustServer")?.let { t ->
                    val file = JdbcConnectionManager.serverCertificate(t.getString("host"), t.getInt("port"))
                    mapOf(t.getString("property") to file.path)
                }
            val server = JdbcConnectionManager.connect(
                connectionId = connectionId,
                jarPath = request.getString("jarPath"),
                driverClassName = request.getString("driverClassName"),
                jdbcUrl = request.getString("jdbcUrl"),
                user = request.optStringOrNull("user"),
                password = request.optStringOrNull("password"),
                properties = properties + certificate.orEmpty(),
            )
            JSONObject().put("product", server.name).put("version", server.version)
        }
        "ping" -> JSONObject().also { JdbcConnectionManager.ping(connectionId) }
        "execute" -> pageJson(JdbcConnectionManager.execute(connectionId, request.getString("sql"), request.optInt("pageRows", 0)))
        "fetch" -> pageJson(JdbcConnectionManager.fetch(connectionId, request.optInt("pageRows", 0)))
        "cancel" -> JSONObject().also { JdbcConnectionManager.cancel(connectionId) }
        "release" -> JSONObject().also { JdbcConnectionManager.release(connectionId) }
        "transaction" -> JSONObject().also { JdbcConnectionManager.transaction(connectionId, request.getString("action")) }
        "close" -> JSONObject().also { JdbcConnectionManager.close(connectionId) }
        "schemas" -> JSONObject().put("schemas", JSONArray(JdbcConnectionManager.schemaNames(connectionId)))
        "introspect" -> {
            val filter = request.optJSONArray("schemas")?.let { arr -> (0 until arr.length()).map { arr.getString(it) } }
            val schemas = JdbcConnectionManager.introspect(connectionId, filter)
            JSONObject().put(
                "schemas",
                JSONArray(
                    schemas.map { schema ->
                        JSONObject().put("name", schema.name).put(
                            "tables",
                            JSONArray(
                                schema.tables.map { table ->
                                    JSONObject()
                                        .put("name", table.name)
                                        .put("kind", table.kind)
                                        .put("description", table.description ?: JSONObject.NULL)
                                        .put(
                                            "columns",
                                            JSONArray(
                                                table.columns.map { c ->
                                                    JSONObject()
                                                        .put("name", c.name)
                                                        .put("dataType", c.dataType)
                                                        .put("nullable", c.nullable)
                                                        .put("isPrimaryKey", c.isPrimaryKey)
                                                        .put("description", c.description ?: JSONObject.NULL)
                                                },
                                            ),
                                        )
                                },
                            ),
                        )
                    },
                ),
            )
        }
        else -> throw JdbcConnectionManager.JdbcError("invalid-request", "unknown op: $op")
    }
}

private fun pageJson(page: Page): JSONObject =
    JSONObject()
        .put(
            "columns",
            JSONArray(
                page.columns.map { c ->
                    JSONObject()
                        .put("name", c.name)
                        .put("dataType", c.dataType)
                        .put("jdbcType", c.jdbcType)
                        .put("precision", c.precision)
                        .put("scale", c.scale)
                        .put("nullable", c.nullable)
                },
            ),
        )
        .put("rows", JSONArray(page.rows.map { row -> JSONArray(row.map { it ?: JSONObject.NULL }) }))
        .put("done", page.done)
        .put("rowsAffected", page.rowsAffected ?: JSONObject.NULL)

private fun JSONObject.optStringOrNull(key: String): String? = if (has(key) && !isNull(key)) getString(key) else null
