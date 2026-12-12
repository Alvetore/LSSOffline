package app.lss.offline.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Test

class SpellQueryResolverTest {
    private val json = Json { ignoreUnknownKeys = true }

    private val sampleSpells = listOf(
        CachedSpellRecord("s1", "fireball", "2024", """{"_id":"s1","slug":"fireball","name":"Огненный шар","level":3,"classes":["wizard","sorcerer"]}"""),
        CachedSpellRecord("s2", "shield", "2024", """{"_id":"s2","slug":"shield","name":"Щит","level":1,"classes":["wizard","sorcerer"]}"""),
        CachedSpellRecord("s1", "fireball", "2014", """{"_id":"s1","slug":"fireball","name":"Огненный шар 2014","level":3,"classes":["wizard"]}""")
    )

    @Test
    fun `prepared spells are separated by level even when the character has no cantrips`() {
        assertEquals("[]", SpellQueryResolver.buildSpellListResponse("none", "2024", sampleSpells))
        assertEquals("[]", SpellQueryResolver.buildSpellListResponse("s2", "2014", sampleSpells))
        val body = SpellQueryResolver.buildSpellListResponse("s1,s2,s2", "2024", sampleSpells)
        val outer = json.parseToJsonElement(body).jsonArray
        assertEquals(10, outer.size)
        assertEquals(0, outer[0].jsonArray.size)
        assertEquals("Щит", outer[1].jsonArray.single().jsonObject["name"]?.jsonPrimitive?.content)
        assertEquals("Огненный шар", outer[3].jsonArray.single().jsonObject["name"]?.jsonPrimitive?.content)
    }

    @Test
    fun `spells by-slug returns flat array matching edition`() {
        assertEquals("[]", SpellQueryResolver.buildSpellsBySlugResponse("shield", "2014", sampleSpells))
        val body = SpellQueryResolver.buildSpellsBySlugResponse("fireball", "2014", sampleSpells)
        val arr = json.parseToJsonElement(body).jsonArray
        assertEquals(1, arr.size)
        assertEquals("Огненный шар 2014", arr[0].jsonObject["name"]?.jsonPrimitive?.content)
    }

    @Test
    fun `spells available groups matching class spells into 10 circles`() {
        val body = SpellQueryResolver.buildAvailableSpellsResponse("wizard", "2024", sampleSpells)
        val circles = json.parseToJsonElement(body).jsonArray
        assertEquals(10, circles.size)
        assertEquals(0, circles[0].jsonArray.size)
        assertEquals("Щит", circles[1].jsonArray[0].jsonObject["name"]?.jsonPrimitive?.content)
        assertEquals("Огненный шар", circles[3].jsonArray[0].jsonObject["name"]?.jsonPrimitive?.content)
    }

    @Test
    fun `custom and sheet projections of the same spell only appear once`() {
        val custom = sampleSpells[1].copy(edition = "custom")
        val spells = listOf(custom) + sampleSpells
        for (edition in listOf("2014", "2024")) {
            val body = SpellQueryResolver.buildAvailableSpellsResponse("wizard", edition, spells)
            assertEquals(1, json.parseToJsonElement(body).jsonArray[1].jsonArray.size)
        }
    }

    @Test
    fun `spells available extracts level from nested system object matching LSS API format`() {
        val lssApiSpells = listOf(
            CachedSpellRecord(
                "m1",
                "vicious-mockery",
                "2024",
                """{"_id":"m1","slug":"vicious-mockery","name":"Язвительная насмешка","classes":["bard"],"system":{"level":0,"source":{"book":"SRD"}}}"""
            ),
            CachedSpellRecord(
                "m2",
                "heroism",
                "2024",
                """{"_id":"m2","slug":"heroism","name":"Героизм","classes":["bard","paladin"],"system":{"level":1,"source":{"book":"SRD"}}}"""
            ),
            CachedSpellRecord(
                "m3",
                "magic-missile",
                "2024",
                """{"_id":"m3","slug":"magic-missile","name":"Волшебная стрела","classes":["wizard","sorcerer"],"system":{"level":1,"source":{"book":"SRD"}}}"""
            )
        )

        val body = SpellQueryResolver.buildAvailableSpellsResponse("bard", "2024", lssApiSpells)
        val circles = json.parseToJsonElement(body).jsonArray
        assertEquals(10, circles.size)
        assertEquals(1, circles[0].jsonArray.size)
        assertEquals("Язвительная насмешка", circles[0].jsonArray[0].jsonObject["name"]?.jsonPrimitive?.content)
        assertEquals(1, circles[1].jsonArray.size)
        assertEquals("Героизм", circles[1].jsonArray[0].jsonObject["name"]?.jsonPrimitive?.content)
        for (lvl in 2..9) {
            assertEquals(0, circles[lvl].jsonArray.size)
        }
        val prepared = SpellQueryResolver.buildSpellListResponse("m2,m1,m3", "2024", lssApiSpells)
        val levels = json.parseToJsonElement(prepared).jsonArray
        assertEquals(1, levels[0].jsonArray.size)
        assertEquals(listOf("m3", "m2"), levels[1].jsonArray.map { it.jsonObject["_id"]!!.jsonPrimitive.content })
    }
}
