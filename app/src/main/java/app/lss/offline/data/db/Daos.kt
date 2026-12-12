package app.lss.offline.data.db

import androidx.room.Dao
import androidx.room.Insert
import androidx.room.OnConflictStrategy
import androidx.room.Query
import kotlinx.coroutines.flow.Flow

@Dao
interface CharacterDao {
    @Query("SELECT * FROM characters ORDER BY sortOrder ASC, localUpdatedAt DESC")
    fun observeAll(): Flow<List<CharacterEntity>>

    @Query("SELECT * FROM characters ORDER BY sortOrder ASC, localUpdatedAt DESC")
    suspend fun getAll(): List<CharacterEntity>

    @Query("SELECT * FROM characters WHERE id = :id LIMIT 1")
    suspend fun getById(id: String): CharacterEntity?

    @Query("SELECT * FROM characters WHERE syncState = 'DIRTY'")
    suspend fun getDirty(): List<CharacterEntity>

    @Query("SELECT * FROM characters WHERE syncState = 'CONFLICT'")
    suspend fun getConflicts(): List<CharacterEntity>

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun upsert(item: CharacterEntity)

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun upsertAll(items: List<CharacterEntity>)

    @Query("DELETE FROM characters WHERE syncState = 'SYNCED' AND id NOT IN (:activeIds)")
    suspend fun deleteSyncedNotIn(activeIds: List<String>)

    @Query("DELETE FROM characters WHERE syncState = 'SYNCED'")
    suspend fun deleteAllSynced()

    @Query("DELETE FROM characters WHERE id = :id")
    suspend fun deleteById(id: String)

    @Query("DELETE FROM characters")
    suspend fun clearAll()
}

@Dao
interface SpellDao {
    @Query("SELECT * FROM spells WHERE cacheKey = :key")
    suspend fun getByKey(key: String): SpellEntity?

    @Query("SELECT * FROM spells")
    suspend fun getAll(): List<SpellEntity>

    @Query("SELECT * FROM spells WHERE cacheKey IN (:keys)")
    suspend fun getByKeys(keys: List<String>): List<SpellEntity>

    @Query("SELECT * FROM spells WHERE edition = :edition")
    suspend fun getByEdition(edition: String): List<SpellEntity>

    @Query("SELECT COUNT(*) FROM spells")
    suspend fun countAll(): Int

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun upsertAll(items: List<SpellEntity>)

    @Query("DELETE FROM spells")
    suspend fun deleteAll()
}

@Dao
interface KvCacheDao {
    @Query("SELECT * FROM kv_cache WHERE cacheKey = :key LIMIT 1")
    suspend fun get(key: String): KvCacheEntity?

    @Query("SELECT cacheKey FROM kv_cache")
    suspend fun getAllKeys(): List<String>

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun upsert(item: KvCacheEntity)

    @Query("DELETE FROM kv_cache WHERE cacheKey = :key")
    suspend fun delete(key: String)

    @Query("DELETE FROM kv_cache WHERE cacheKey LIKE '/%'")
    suspend fun clearApiCache()

    @Query("DELETE FROM kv_cache")
    suspend fun deleteAll()
}
