package app.lss.offline.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put

enum class PatchKind {
    SHEET,
    METADATA
}

data class PatchMergeResult(
    val mergedCharacterJson: String,
    val syntheticResponseJson: String,
    val patchKind: PatchKind,
    val metadataKeys: Map<String, JsonElement>
)

data class CharacterAssetRequirements(
    val edition: String,
    val spellIds: Set<String>,
    val spellSlugs: Set<String>,
    val avatarUrls: Set<String>
)

object CharacterDocumentMerger {
    private val json = Json { ignoreUnknownKeys = true }

    private val STRIP_FROM_CHARACTER_DOC = setOf("clientUpdatedAt", "sessionId", "_id", "updatedAt")

    fun extractId(rawJson: String): String? =
        runCatching { json.parseToJsonElement(rawJson).jsonObject["_id"]?.jsonPrimitive?.takeIf { it.isString }?.content?.takeIf { it.isNotBlank() } }
            .getOrNull()

    fun extractUpdatedAt(rawJson: String): String? =
        runCatching {
            json.parseToJsonElement(rawJson).jsonObject["updatedAt"]?.jsonPrimitive
                ?.takeIf { it.isString }?.content?.takeIf { it.isNotBlank() }
        }.getOrNull()

    fun isNoOpPatch(existingCharJson: String?, patchBodyJson: String): Boolean {
        if (existingCharJson.isNullOrBlank()) return false
        val existingObj = runCatching { json.parseToJsonElement(existingCharJson).jsonObject }.getOrNull()
            ?: return false
        val patchObj = runCatching { json.parseToJsonElement(patchBodyJson).jsonObject }.getOrNull()
            ?: return false

        for ((key, newVal) in patchObj) {
            if (key in STRIP_FROM_CHARACTER_DOC) continue
            val oldVal = existingObj[key]
            if (oldVal == null) {
                if (key == "wizard" && newVal is JsonObject && newVal.isEmpty()) continue
                return false
            }
            if (key == "data") {
                val oldStr = runCatching { oldVal.jsonPrimitive.content }.getOrNull() ?: return false
                val newStr = runCatching { newVal.jsonPrimitive.content }.getOrNull() ?: return false
                if (!areDataStringsEquivalent(oldStr, newStr)) return false
            } else if (oldVal != newVal) {
                return false
            }
        }
        return true
    }

    private fun areDataStringsEquivalent(oldData: String, newData: String): Boolean {
        if (oldData == newData) return true
        val oldObj = runCatching { json.parseToJsonElement(oldData).jsonObject }.getOrNull() ?: return false
        val newObj = runCatching { json.parseToJsonElement(newData).jsonObject }.getOrNull() ?: return false
        return comparableData(oldObj) == comparableData(newObj)
    }

    // LSS removes generated editor toolbar IDs when it opens a rich text field.
    // Normalize only these UI IDs for comparison. Never strip IDs from saved data.
    private fun comparableData(data: JsonObject): JsonObject {
        val fields = data.toMutableMap()
        fields.remove("createdAt")
        val text = fields["text"] as? JsonObject ?: return JsonObject(fields)
        fields["text"] = JsonObject(text.mapValues { (key, block) ->
            val value = (block as? JsonObject)?.get("value") as? JsonObject ?: return@mapValues block
            val id = (value["id"] as? JsonPrimitive)?.content ?: return@mapValues block
            val prefix = "hover-toolbar-$key-"
            if (value["data"] is JsonObject && id.startsWith(prefix) &&
                id.length > prefix.length && id.drop(prefix.length).all { it.isDigit() }
            ) JsonObject(block + ("value" to JsonObject(value - "id"))) else block
        })
        return JsonObject(fields)
    }

    fun applyLocalPatch(
        existingCharJson: String?,
        charId: String,
        patchBodyJson: String,
        nowIso: String
    ): PatchMergeResult {
        val existingObj = existingCharJson
            ?.let { runCatching { json.parseToJsonElement(it).jsonObject }.getOrNull() }
            ?: buildJsonObject { put("_id", charId) }

        val patchObj = json.parseToJsonElement(patchBodyJson).jsonObject
        val isSheetPatch = patchObj.containsKey("data")
        val patchKind = if (isSheetPatch) PatchKind.SHEET else PatchKind.METADATA

        val metadataKeys = linkedMapOf<String, JsonElement>()
        val merged = existingObj.toMutableMap()
        merged["_id"] = JsonPrimitive(charId)
        merged["updatedAt"] = JsonPrimitive(nowIso)

        for ((key, value) in patchObj) {
            if (key in STRIP_FROM_CHARACTER_DOC) continue
            merged[key] = value
            if (key != "data" && !(isSheetPatch && key == "wizard")) {
                metadataKeys[key] = value
            }
        }

        val mergedDoc = JsonObject(merged)
        val responseObj = buildJsonObject {
            put("_id", charId)
            put("updatedAt", nowIso)
        }

        return PatchMergeResult(
            mergedCharacterJson = json.encodeToString(JsonObject.serializer(), mergedDoc),
            syntheticResponseJson = json.encodeToString(JsonObject.serializer(), responseObj),
            patchKind = patchKind,
            metadataKeys = metadataKeys
        )
    }

    fun copyMetadata(raw: String, pending: String?): String? {
        val doc = json.parseToJsonElement(raw).jsonObject
        val fields = doc.filterKeys { it in setOf("tags", "spells", "edition", "sheetEdition") }.toMutableMap()
        if (pending != null) fields.putAll(json.parseToJsonElement(pending).jsonObject)
        return fields.takeIf { it.isNotEmpty() }?.let { JsonObject(it).toString() }
    }

    fun buildSheetPatchBody(
        localCharJson: String,
        clientUpdatedAt: String?
    ): String {
        val doc = json.parseToJsonElement(localCharJson).jsonObject
        val body = buildJsonObject {
            doc["data"]?.let { put("data", it) }
            put("wizard", doc["wizard"] ?: buildJsonObject {})
            if (!clientUpdatedAt.isNullOrBlank()) {
                put("clientUpdatedAt", clientUpdatedAt)
            }
        }
        return json.encodeToString(JsonObject.serializer(), body)
    }

    fun buildMetadataPatchBody(
        metadataFieldsJson: String,
        clientUpdatedAt: String?
    ): String {
        val metaObj = json.parseToJsonElement(metadataFieldsJson).jsonObject
        val mutable = metaObj.toMutableMap()
        if (!clientUpdatedAt.isNullOrBlank()) {
            mutable["clientUpdatedAt"] = JsonPrimitive(clientUpdatedAt)
        }
        return json.encodeToString(JsonObject.serializer(), JsonObject(mutable))
    }

    fun mergePendingMetadata(existingMetadataJson: String?, newKeys: Map<String, JsonElement>): String {
        val base = existingMetadataJson
            ?.let { runCatching { json.parseToJsonElement(it).jsonObject }.getOrNull() }
            ?.toMutableMap()
            ?: linkedMapOf()
        for ((k, v) in newKeys) {
            base[k] = v
        }
        return json.encodeToString(JsonObject.serializer(), JsonObject(base))
    }

    fun rebuildCharacterListJson(characterRawJsons: List<String>): String {
        val elements = characterRawJsons.mapNotNull { raw ->
            runCatching { json.parseToJsonElement(raw) }.getOrNull()
        }
        return json.encodeToString(JsonArray.serializer(), buildJsonArray {
            elements.forEach { add(it) }
        })
    }

    fun extractAssetRequirements(charRawJson: String): CharacterAssetRequirements {
        val doc = runCatching { json.parseToJsonElement(charRawJson).jsonObject }.getOrNull()
            ?: return CharacterAssetRequirements("2024", emptySet(), emptySet(), emptySet())

        val spellsObj = doc["spells"] as? JsonObject
        val edition = listOf(doc["edition"], spellsObj?.get("edition"))
            .mapNotNull { (it as? JsonPrimitive)?.content }
            .firstOrNull { it == "2014" || it == "2024" } ?: "2024"

        val spellIds = linkedSetOf<String>()
        val spellSlugs = linkedSetOf<String>()
        val avatarUrls = linkedSetOf<String>()

        if (spellsObj != null) {
            for (listKey in listOf("book", "prepared", "slotless")) {
                val arr = spellsObj[listKey] as? JsonArray ?: continue
                for (elem in arr) {
                    val value = runCatching { elem.jsonPrimitive.content }.getOrNull()?.trim().orEmpty()
                    if (value.isNotEmpty()) {
                        if (isMongoObjectId(value)) spellIds.add(value) else spellSlugs.add(value)
                    }
                }
            }
            val granted = spellsObj["granted"] as? JsonArray
            if (granted != null) {
                for (item in granted) {
                    val id = (item as? JsonObject)?.get("id")?.jsonPrimitive?.content?.trim().orEmpty()
                    if (id.isNotEmpty()) spellIds.add(id)
                }
            }
            val pending = spellsObj["pending"] as? JsonArray
            if (pending != null) {
                for (item in pending) {
                    val slug = (item as? JsonObject)?.get("slug")?.jsonPrimitive?.content?.trim().orEmpty()
                    if (slug.isNotEmpty()) spellSlugs.add(slug)
                }
            }
        }

        val dataStr = runCatching { doc["data"]?.jsonPrimitive?.content }.getOrNull()
        if (!dataStr.isNullOrBlank()) {
            val dataObj = runCatching { json.parseToJsonElement(dataStr).jsonObject }.getOrNull()
            val info = dataObj?.get("spellsInfo") as? JsonObject
            val available = info?.get("available") as? JsonObject
            (available?.get("spells") as? JsonArray)?.forEach { item ->
                (item as? JsonPrimitive)?.content?.takeIf(::isMongoObjectId)?.let(spellIds::add)
            }
            val avatarObj = dataObj?.get("avatar") as? JsonObject
            if (avatarObj != null) {
                for (key in listOf("jpeg", "webp", "url")) {
                    val url = runCatching { avatarObj[key]?.jsonPrimitive?.content }.getOrNull()?.trim()
                    if (!url.isNullOrBlank() && url.startsWith("http")) {
                        avatarUrls.add(UrlRouter.normalizeAvatarUrl(url))
                    }
                }
            }
        }

        return CharacterAssetRequirements(
            edition = edition,
            spellIds = spellIds,
            spellSlugs = spellSlugs,
            avatarUrls = avatarUrls
        )
    }

    private fun isMongoObjectId(value: String): Boolean =
        value.length == 24 && value.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }
}
