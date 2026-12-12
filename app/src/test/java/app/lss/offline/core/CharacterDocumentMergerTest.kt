package app.lss.offline.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class CharacterDocumentMergerTest {
    private val json = Json { ignoreUnknownKeys = true }

    @Test
    fun `merges sheet patch preserving unknown server fields and outputs valid LSS response`() {
        val existing = """
            {
              "_id": "char123",
              "updatedAt": "2026-12-01T10:00:00.000Z",
              "access": "owner",
              "edition": "2024",
              "rooms": ["room-1"],
              "data": "{\"name\":{\"value\":\"Ольф\"}}",
              "wizard": {"step": "spells", "dismissed": true}
            }
        """.trimIndent()

        val patch = """
            {
              "data": "{\"name\":{\"value\":\"Ольф\"},\"vitality\":{\"hp-current\":{\"value\":42}}}",
              "wizard": {"step": "spells", "dismissed": true},
              "clientUpdatedAt": "2026-12-01T10:00:00.000Z"
            }
        """.trimIndent()

        val res = CharacterDocumentMerger.applyLocalPatch(
            existingCharJson = existing,
            charId = "char123",
            patchBodyJson = patch,
            nowIso = "2026-12-01T15:30:00.000Z"
        )

        assertEquals(PatchKind.SHEET, res.patchKind)

        val mergedObj = json.parseToJsonElement(res.mergedCharacterJson).jsonObject
        assertEquals("owner", mergedObj["access"]?.jsonPrimitive?.content)
        assertEquals("2024", mergedObj["edition"]?.jsonPrimitive?.content)
        assertEquals("2026-12-01T15:30:00.000Z", mergedObj["updatedAt"]?.jsonPrimitive?.content)
        assertTrue(mergedObj["data"]?.jsonPrimitive?.content?.contains("42") == true)
        assertTrue(!mergedObj.containsKey("clientUpdatedAt"))

        val respObj = json.parseToJsonElement(res.syntheticResponseJson).jsonObject
        assertEquals("char123", respObj["_id"]?.jsonPrimitive?.content)
        assertEquals("2026-12-01T15:30:00.000Z", respObj["updatedAt"]?.jsonPrimitive?.content)

        val outbound = CharacterDocumentMerger.buildSheetPatchBody(
            res.mergedCharacterJson,
            "2026-12-01T10:00:00.000Z"
        )
        val outboundObj = json.parseToJsonElement(outbound).jsonObject
        assertEquals("2026-12-01T10:00:00.000Z", outboundObj["clientUpdatedAt"]?.jsonPrimitive?.content)
        assertTrue(outboundObj["data"]?.jsonPrimitive?.content?.contains("42") == true)
    }

    @Test
    fun `loads available spell ids in the sheet rules edition`() {
        val doc = """{"edition":"2014","spells":{"edition":"2024"},"data":"{\"spellsInfo\":{\"available\":{\"spells\":[\"65c0a1b2c3d4e5f60718293d\"]}}}"}"""
        val assets = CharacterDocumentMerger.extractAssetRequirements(doc)
        assertEquals("2014", assets.edition)
        assertEquals(setOf("65c0a1b2c3d4e5f60718293d"), assets.spellIds)
    }

    @Test
    fun `opening rich text drops only generated toolbar ids without editing the sheet`() {
        val original = """{"data":"{\"text\":{\"traits\":{\"value\":{\"id\":\"hover-toolbar-traits-0576658\",\"data\":{\"text\":\"A\"}}}}}"}"""
        val opened = """{"data":"{\"text\":{\"traits\":{\"value\":{\"data\":{\"text\":\"A\"}}}}}","wizard":{}}"""
        assertTrue(CharacterDocumentMerger.isNoOpPatch(original, opened))
        assertTrue(!CharacterDocumentMerger.isNoOpPatch(original, opened.replace("A", "B")))
        assertTrue(!CharacterDocumentMerger.isNoOpPatch(original.replace("hover-toolbar-traits", "resource"), opened))
    }

    @Test
    fun `extracts spell ids, slugs, and normalized avatars from character doc`() {
        val doc = """
            {
              "_id": "c1",
              "edition": "2014",
              "spells": {
                "book": ["65c0a1b2c3d4e5f60718293a", "fireball"],
                "prepared": ["65c0a1b2c3d4e5f60718293b"],
                "granted": [{"id": "65c0a1b2c3d4e5f60718293c", "source": "feat"}],
                "pending": [{"slug": "shield"}]
              },
              "data": "{\"avatar\":{\"jpeg\":\"https://lss-s3-files.s3.amazonaws.com/avatar/1.jpeg\",\"webp\":\"https://hotbox.longstoryshort.app/avatar/1.webp\"}}"
            }
        """.trimIndent()

        val reqs = CharacterDocumentMerger.extractAssetRequirements(doc)
        assertEquals("2014", reqs.edition)
        assertEquals(
            setOf("65c0a1b2c3d4e5f60718293a", "65c0a1b2c3d4e5f60718293b", "65c0a1b2c3d4e5f60718293c"),
            reqs.spellIds
        )
        assertEquals(setOf("fireball", "shield"), reqs.spellSlugs)
        assertEquals(
            setOf(
                "https://hotbox.longstoryshort.app/avatar/1.jpeg",
                "https://hotbox.longstoryshort.app/avatar/1.webp"
            ),
            reqs.avatarUrls
        )
    }

    @Test
    fun `rebuilds character list array cleanly`() {
        val list = CharacterDocumentMerger.rebuildCharacterListJson(
            listOf("""{"_id":"1"}""", """{"_id":"2"}""")
        )
        val arr = json.parseToJsonElement(list).jsonArray
        assertEquals(2, arr.size)
        assertEquals("2", arr[1].jsonObject["_id"]?.jsonPrimitive?.content)
    }

    @Test
    fun `isNoOpPatch ignores identical data differing only in createdAt or key order`() {
        val existing = """{"_id":"c1","wizard":{"step":"spells"},"data":"{\"createdAt\":\"2026-01-01\",\"name\":{\"value\":\"A\"}}"}"""
        val samePatch = """{"data":"{\"name\":{\"value\":\"A\"},\"createdAt\":\"2026-12-01\"}","wizard":{"step":"spells"},"clientUpdatedAt":"2026-01-01"}"""
        val changedPatch = """{"data":"{\"name\":{\"value\":\"B\"}}","wizard":{"step":"spells"}}"""
        assertTrue(CharacterDocumentMerger.isNoOpPatch(existing, samePatch))
        assertTrue(!CharacterDocumentMerger.isNoOpPatch(existing, changedPatch))

        val noWizardExisting = """{"_id":"c2","data":"{\"name\":{\"value\":\"A\"}}"}"""
        val emptyWizardPatch = """{"data":"{\"name\":{\"value\":\"A\"},\"createdAt\":\"2026-12-01\"}","wizard":{},"clientUpdatedAt":"2026-01-01"}"""
        assertTrue(CharacterDocumentMerger.isNoOpPatch(noWizardExisting, emptyWizardPatch))
    }
}
