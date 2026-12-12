package app.lss.offline.data.db

import androidx.room.Entity
import androidx.room.Index
import androidx.room.PrimaryKey

enum class SyncState {
    SYNCED,
    DIRTY,
    CONFLICT
}

@kotlinx.serialization.Serializable
@Entity(tableName = "characters")
data class CharacterEntity(
    @PrimaryKey val id: String,
    val rawJson: String,
    val baseServerJson: String? = null,
    val baseUpdatedAt: String? = null,
    val localUpdatedAt: String? = null,
    val hasPendingSheetPatch: Boolean = false,
    val pendingMetadataJson: String? = null,
    val syncState: SyncState = SyncState.SYNCED,
    val conflictServerJson: String? = null,
    val conflictServerUpdatedAt: String? = null,
    val sortOrder: Int = 0
)

@Entity(
    tableName = "spells",
    indices = [
        Index("edition"),
        Index("slug"),
        Index("spellId")
    ]
)
data class SpellEntity(
    @PrimaryKey val cacheKey: String,
    val spellId: String,
    val slug: String,
    val edition: String,
    val rawJson: String
)

@Entity(tableName = "kv_cache")
data class KvCacheEntity(
    @PrimaryKey val cacheKey: String,
    val rawJson: String,
    val updatedAtMs: Long
)
