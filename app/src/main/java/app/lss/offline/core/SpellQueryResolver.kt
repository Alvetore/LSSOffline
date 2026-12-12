package app.lss.offline.core

import java.net.URLDecoder
import java.text.Collator
import java.util.Locale
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.intOrNull
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

data class CachedSpellRecord(
    val spellId: String,
    val slug: String,
    val edition: String,
    val rawJson: String
)

object SpellQueryResolver {
    private val json = Json { ignoreUnknownKeys = true }

    fun parseQueryParams(rawQuery: String?): Map<String, String> {
        if (rawQuery.isNullOrBlank()) return emptyMap()
        val map = linkedMapOf<String, String>()
        for (part in rawQuery.split('&')) {
            if (part.isBlank()) continue
            val idx = part.indexOf('=')
            val key = decode(if (idx >= 0) part.substring(0, idx) else part)
            val value = decode(if (idx >= 0) part.substring(idx + 1) else "")
            map[key] = value
        }
        return map
    }

    private fun indexSpells(
        edition: String,
        spells: List<CachedSpellRecord>,
        key: (CachedSpellRecord) -> String
    ): Map<String, CachedSpellRecord> = buildMap {
        for (spell in spells) {
            when (spell.edition) {
                edition -> put(key(spell), spell)
                "custom" -> putIfAbsent(key(spell), spell)
            }
        }
    }

    // Both sheet views use the array index as the spell level (0 = cantrips).
    fun buildSpellListResponse(
        idsParam: String?,
        edition: String,
        spells: List<CachedSpellRecord>
    ): String {
        val requestedIds = idsParam
            ?.split(',')
            ?.map { it.trim() }
            ?.filter { it.isNotEmpty() && it != "none" }
            ?: emptyList()

        if (requestedIds.isEmpty()) return "[]"

        val byId = indexSpells(edition, spells) { it.spellId }
        val matched = requestedIds.distinct().mapNotNull { byId[it] }
        return if (matched.isEmpty()) "[]" else groupByLevel(matched)
    }

    /**
     * LSS `/spells/by-slug/?slugs=...&edition=...` returns a flat JSON array `[spell1, ...]`.
     */
    fun buildSpellsBySlugResponse(
        slugsParam: String?,
        edition: String,
        spells: List<CachedSpellRecord>
    ): String {
        val requestedSlugs = slugsParam
            ?.split(',')
            ?.map { it.trim() }
            ?.filter { it.isNotEmpty() }
            ?: emptyList()

        if (requestedSlugs.isEmpty()) return "[]"

        val bySlug = indexSpells(edition, spells) { it.slug }
        val matched = requestedSlugs.distinct().mapNotNull { bySlug[it]?.rawJson }
        return "[${matched.joinToString(",")}]"
    }

    /**
     * LSS `/spells/available/?classes=...&edition=...` returns an array of 10 buckets
     * indexed by spell circle `0..9` (`spellsByCircle`).
     */
    fun buildAvailableSpellsResponse(
        classesParam: String?,
        edition: String,
        spells: List<CachedSpellRecord>
    ): String {
        val requestedClasses = classesParam
            ?.split(',')
            ?.map { it.trim().lowercase() }
            ?.filter { it.isNotEmpty() }
            ?.toSet()
            ?: emptySet()

        val candidates = indexSpells(edition, spells) { it.spellId }
        return groupByLevel(candidates.values, requestedClasses)
    }

    private fun groupByLevel(spells: Collection<CachedSpellRecord>, requestedClasses: Set<String> = emptySet()): String {
        val buckets = Array(10) { mutableListOf<JsonObject>() }
        for (record in spells) {
            val obj = runCatching { json.parseToJsonElement(record.rawJson).jsonObject }.getOrNull()
                ?: continue
            if (requestedClasses.isNotEmpty() && !matchesAnyClass(obj, requestedClasses)) {
                continue
            }
            val level = extractSpellLevel(obj).coerceIn(0, 9)
            buckets[level].add(obj)
        }

        // LSS sorts each level by name, independently of the order of IDs in the export.
        val byName = compareBy<JsonObject, String>(Collator.getInstance(Locale.forLanguageTag("ru"))) {
            (it["name"] as? JsonPrimitive)?.content.orEmpty()
        }
        return JsonArray(buckets.map { JsonArray(it.sortedWith(byName)) }).toString()
    }

    private fun extractSpellLevel(obj: JsonObject): Int {
        val systemObj = runCatching { obj["system"]?.jsonObject }.getOrNull()
        val fromSystem = systemObj?.get("level")?.jsonPrimitive?.let { prim ->
            prim.intOrNull ?: prim.content.trim().toIntOrNull()
        }
        if (fromSystem != null) return fromSystem

        val topLevel = obj["level"]?.jsonPrimitive?.let { prim ->
            prim.intOrNull ?: prim.content.trim().toIntOrNull()
        }
        return topLevel ?: 0
    }

    private fun matchesAnyClass(obj: JsonObject, requestedClasses: Set<String>): Boolean {
        val classesArr = obj["classes"] as? JsonArray ?: return false
        for (elem in classesArr) {
            val clsName = when (elem) {
                is JsonObject -> elem["slug"]?.jsonPrimitive?.content
                    ?: elem["id"]?.jsonPrimitive?.content
                    ?: elem["name"]?.jsonPrimitive?.content
                else -> runCatching { elem.jsonPrimitive.content }.getOrNull()
            }?.trim()?.lowercase()
            if (!clsName.isNullOrBlank() && clsName in requestedClasses) {
                return true
            }
        }
        return false
    }

    private fun decode(s: String): String =
        runCatching { URLDecoder.decode(s, "UTF-8") }.getOrDefault(s)
}
