package dev.omnisql.sidecar

import org.json.JSONObject
import java.io.BufferedReader
import java.io.ByteArrayOutputStream
import java.io.StringReader
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class MainTest {
    private val h2JarPath = Class.forName("org.h2.Driver").protectionDomain.codeSource.location.toURI().path

    /** Handles [lines] one after another, waiting for each response, as the app does. */
    private fun converse(vararg lines: String): List<JSONObject> =
        lines.map { line ->
            val out = ByteArrayOutputStream()
            serve(BufferedReader(StringReader(line + "\n")), out)
            JSONObject(out.toString(Charsets.UTF_8).trim())
        }

    /** Requests that depend on each other go through [handle] in order. */
    private fun inOrder(vararg lines: String): List<JSONObject> = lines.map { handle(JSONObject(it)) }

    @Test
    fun `serve answers every line, matched by id, and closes connections at end of input`() {
        val id = "serve-${System.nanoTime()}"
        val connect =
            JSONObject()
                .put("id", 7).put("op", "connect").put("connectionId", id)
                .put("jarPath", h2JarPath).put("driverClassName", "org.h2.Driver")
                .put("jdbcUrl", "jdbc:h2:mem:$id").put("user", "sa").put("password", "")
        val out = ByteArrayOutputStream()
        serve(BufferedReader(StringReader("$connect\n\n" + """{"id": 8, "op": "nope"}""" + "\n")), out)
        val responses = out.toString(Charsets.UTF_8).trim().lines().map(::JSONObject).associateBy { it.getInt("id") }
        assertEquals(setOf(7, 8), responses.keys)
        assertTrue(responses.getValue(7).getBoolean("ok"))
        assertFalse(responses.getValue(8).getBoolean("ok"))
        assertEquals(0, dev.omnisql.sidecar.jdbc.JdbcConnectionManager.openHandleCount())
    }

    @Test
    fun `answers each request on its own line with the request id`() {
        val id = "main-${System.nanoTime()}"
        val connect =
            JSONObject()
                .put("id", 1).put("op", "connect").put("connectionId", id)
                .put("jarPath", h2JarPath).put("driverClassName", "org.h2.Driver")
                .put("jdbcUrl", "jdbc:h2:mem:$id;DB_CLOSE_DELAY=-1").put("user", "sa").put("password", "")
        val responses =
            inOrder(
                connect.toString(),
                """{"id": 2, "op": "execute", "connectionId": "$id", "sql": "create table t (n int, amount decimal(15,2), label varchar(10))", "pageRows": 10}""",
                """{"id": 3, "op": "execute", "connectionId": "$id", "sql": "insert into t values (1, 1.50, 'um'), (2, 12345678901.25, 'dois'), (3, null, 'três')", "pageRows": 10}""",
                """{"id": 4, "op": "execute", "connectionId": "$id", "sql": "select n, amount, label from t order by n", "pageRows": 2}""",
                """{"id": 5, "op": "fetch", "connectionId": "$id", "pageRows": 2}""",
                """{"id": 6, "op": "close", "connectionId": "$id"}""",
            )
        assertTrue(responses.all { it.getBoolean("ok") }, responses.toString())
        assertEquals((1..6).toList(), responses.map { it.getInt("id") })
        assertEquals(3, responses[2].getInt("rowsAffected"))
        val first = responses[3]
        assertFalse(first.getBoolean("done"))
        val amount = first.getJSONArray("columns").getJSONObject(1)
        assertEquals(15, amount.getInt("precision"))
        assertEquals(2, amount.getInt("scale"))
        assertEquals("12345678901.25", first.getJSONArray("rows").getJSONArray(1).getString(1))
        val last = responses[4]
        assertTrue(last.getBoolean("done"))
        assertEquals("três", last.getJSONArray("rows").getJSONArray(0).getString(2))
        assertTrue(last.getJSONArray("rows").getJSONArray(0).isNull(1))
    }

    @Test
    fun `transactions go through their own operation and the server is named`() {
        val id = "tx-${System.nanoTime()}"
        val url = "jdbc:h2:mem:$id;DB_CLOSE_DELAY=-1"
        val connect =
            JSONObject()
                .put("op", "connect").put("connectionId", id).put("jarPath", h2JarPath).put("driverClassName", "org.h2.Driver")
                .put("jdbcUrl", url).put("properties", JSONObject().put("user", "sa").put("password", ""))
        val responses =
            inOrder(
                connect.toString(),
                """{"op": "execute", "connectionId": "$id", "sql": "create table t (n int)", "pageRows": 10}""",
                """{"op": "transaction", "connectionId": "$id", "action": "begin"}""",
                """{"op": "execute", "connectionId": "$id", "sql": "insert into t values (1)", "pageRows": 10}""",
                """{"op": "transaction", "connectionId": "$id", "action": "rollback"}""",
                """{"op": "execute", "connectionId": "$id", "sql": "select count(*) from t", "pageRows": 10}""",
                """{"op": "transaction", "connectionId": "$id", "action": "sideways"}""",
                """{"op": "close", "connectionId": "$id"}""",
            )
        assertEquals("H2", responses[0].getString("product"))
        assertTrue(responses[0].getString("version").isNotEmpty())
        assertEquals(0, responses[5].getJSONArray("rows").getJSONArray(0).getInt(0))
        assertEquals("invalid-request", responses[6].getString("causeTag"))
        assertTrue(responses.filterIndexed { i, _ -> i != 6 }.all { it.getBoolean("ok") }, responses.toString())
    }

    @Test
    fun `reports failures with a cause and keeps serving`() {
        val responses =
            converse(
                """{"id": 1, "op": "execute", "connectionId": "missing", "sql": "select 1", "pageRows": 10}""",
                """{"id": 2, "op": "nope"}""",
                "not json",
            )
        assertEquals("unsupported", responses[0].getString("causeTag"))
        assertEquals("invalid-request", responses[1].getString("causeTag"))
        assertEquals("invalid-request", responses[2].getString("causeTag"))
        assertTrue(responses.none { it.getBoolean("ok") })
    }
}
