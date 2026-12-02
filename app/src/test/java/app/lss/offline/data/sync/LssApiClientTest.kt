package app.lss.offline.data.sync

import kotlinx.coroutines.test.runTest
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Before
import org.junit.Test

class LssApiClientTest {
    private lateinit var server: MockWebServer
    private lateinit var client: LssApiClient

    @Before
    fun setUp() {
        server = MockWebServer()
        server.start()
        client = LssApiClient(
            apiBaseUrl = server.url("/").toString().removeSuffix("/"),
            webBaseUrl = server.url("/").toString().removeSuffix("/")
        )
    }

    @After
    fun tearDown() {
        server.shutdown()
    }

    @Test
    fun `sends Bearer token and parses patch response`() = runTest {
        server.enqueue(MockResponse().setResponseCode(200).setBody("""{"_id":"c1","updatedAt":"2026-12-01T20:00:00Z"}"""))
        val resp = client.patchApi("/character/c1/", """{"data":"{}"}""", "my-jwt-token")
        val recorded = server.takeRequest()
        assertEquals("PATCH", recorded.method)
        assertEquals("Bearer my-jwt-token", recorded.getHeader("Authorization"))
        assertEquals("""{"_id":"c1","updatedAt":"2026-12-01T20:00:00Z"}""", resp)
    }

    @Test
    fun `throws ApiHttpException with 401 status on expired jwt`() {
        server.enqueue(MockResponse().setResponseCode(401).setBody("""{"message":"Unauthorized"}"""))
        val ex = assertThrows(ApiHttpException::class.java) {
            kotlinx.coroutines.runBlocking {
                client.getApi("/auth/user/", "expired")
            }
        }
        assertEquals(401, ex.statusCode)
    }
}
