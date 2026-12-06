package io.github.jedipunkz.comlink.data

import android.content.Context
import kotlinx.coroutines.flow.StateFlow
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
    private val store = JsonListStore(context, "keys", "keys", ImportedKey::id, ImportedKey::toJson) {
        ImportedKey.fromJson(it)
    }
    val keys: StateFlow<List<ImportedKey>> = store.items

    /**
     * Read [text] (OpenSSH or PEM; [passphrase] if it is encrypted) and store
     * it. Throws if the key cannot be read. Call off the main thread.
     */
    fun import(name: String, text: String, passphrase: String?): ImportedKey {
        val parsed = importPrivateKey(text, passphrase?.takeIf { it.isNotEmpty() })
        val key = ImportedKey(
            id = UUID.randomUUID().toString(),
            name = name.ifBlank { parsed.publicKeyOpenssh.substringAfterLast(' ') },
            publicKey = parsed.publicKeyOpenssh,
            sealedPrivateKey = Sealer.seal(parsed.privateKeyOpenssh),
        )
        store.upsert(key)
        return key
    }

    fun get(id: String): ImportedKey? = store.get(id)

    fun delete(id: String) = store.delete(id)

    /** Re-seal keys sealed by earlier versions ([Sealer.reseal]). True if there were any. */
    fun reseal(): Boolean {
        var found = false
        store.update { list ->
            found = list.any { Sealer.isLegacy(it.sealedPrivateKey) }
            if (found) list.map { it.copy(sealedPrivateKey = Sealer.reseal(it.sealedPrivateKey)) } else list
        }
        return found
    }
}
