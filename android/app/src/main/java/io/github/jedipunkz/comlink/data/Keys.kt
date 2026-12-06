package io.github.jedipunkz.comlink.data

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID
import uniffi.comlink_ffi.importPrivateKey

/** A private key pasted by the user. The private key is stored sealed. */
data class ImportedKey(
    val id: String,
    val name: String,
    val publicKey: String,
    val sealedPrivateKey: String,
) {
    fun toJson(): JSONObject = JSONObject()
        .put("id", id)
        .put("name", name)
        .put("publicKey", publicKey)
        .put("sealedPrivateKey", sealedPrivateKey)

    companion object {
        fun fromJson(o: JSONObject) = ImportedKey(
            id = o.getString("id"),
            name = o.getString("name"),
            publicKey = o.getString("publicKey"),
            sealedPrivateKey = o.getString("sealedPrivateKey"),
        )
    }
}

/** Imported keys, in the app's private preferences. */
class KeyRepository(context: Context) {
    private val prefs = context.getSharedPreferences("keys", Context.MODE_PRIVATE)
    private val _keys = MutableStateFlow(load())
    val keys: StateFlow<List<ImportedKey>> = _keys

    /**
     * Read [text] (OpenSSH or PEM; [passphrase] if it is encrypted) and store
     * it. Throws if the key cannot be read. Call off the main thread.
     */
    @Synchronized
    fun import(name: String, text: String, passphrase: String?): ImportedKey {
        val parsed = importPrivateKey(text, passphrase?.takeIf { it.isNotEmpty() })
        val key = ImportedKey(
            id = UUID.randomUUID().toString(),
            name = name.ifBlank { parsed.publicKeyOpenssh.substringAfterLast(' ') },
            publicKey = parsed.publicKeyOpenssh,
            sealedPrivateKey = Sealer.seal(parsed.privateKeyOpenssh),
        )
        store(_keys.value + key)
        return key
    }

    fun get(id: String): ImportedKey? = _keys.value.find { it.id == id }

    @Synchronized
    fun delete(id: String) = store(_keys.value.filterNot { it.id == id })

    /** Re-seal keys sealed by earlier versions ([Sealer.reseal]). True if there were any. */
    @Synchronized
    fun reseal(): Boolean {
        val list = _keys.value
        if (list.none { Sealer.isLegacy(it.sealedPrivateKey) }) return false
        store(list.map { it.copy(sealedPrivateKey = Sealer.reseal(it.sealedPrivateKey)) })
        return true
    }

    private fun store(list: List<ImportedKey>) {
        val array = JSONArray()
        list.forEach { array.put(it.toJson()) }
        prefs.edit().putString(KEY, array.toString()).apply()
        _keys.value = list
    }

    private fun load(): List<ImportedKey> {
        val json = prefs.getString(KEY, null) ?: return emptyList()
        val array = JSONArray(json)
        return (0 until array.length()).map { ImportedKey.fromJson(array.getJSONObject(it)) }
    }

    private companion object {
        const val KEY = "keys"
    }
}
