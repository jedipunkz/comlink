package io.github.jedipunkz.comlink.data

import android.content.Context
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONObject
import java.util.UUID

const val DEFAULT_PORT = 22
const val DEFAULT_AGENT_COMMAND = "comlink-agent bridge"

/** [Host.keyId] values other than an imported key's ID. */
const val DEVICE_KEY = "device"
const val NO_KEY = ""

data class Host(
    val id: String = UUID.randomUUID().toString(),
    val label: String,
    val hostname: String,
    val port: Int = DEFAULT_PORT,
    val user: String,
    val agentCommand: String = DEFAULT_AGENT_COMMAND,
    /** [DEVICE_KEY], [NO_KEY] or an [ImportedKey] ID. Tried before the password. */
    val keyId: String = DEVICE_KEY,
    /** Password, sealed with [Sealer]; null if none. */
    val sealedPassword: String? = null,
) {
    val title: String get() = label.ifBlank { "$user@$hostname" }

    fun toJson(): JSONObject = JSONObject()
        .put("id", id)
        .put("label", label)
        .put("hostname", hostname)
        .put("port", port)
        .put("user", user)
        .put("agentCommand", agentCommand)
        .put("keyId", keyId)
        .put("sealedPassword", sealedPassword)

    companion object {
        fun fromJson(o: JSONObject) = Host(
            id = o.getString("id"),
            label = o.optString("label"),
            hostname = o.getString("hostname"),
            port = o.optInt("port", DEFAULT_PORT),
            user = o.getString("user"),
            agentCommand = o.optString("agentCommand", DEFAULT_AGENT_COMMAND),
            keyId = o.optString("keyId", DEVICE_KEY),
            sealedPassword = if (o.has("sealedPassword")) o.getString("sealedPassword") else null,
        )
    }
}

/** Saved hosts, in the app's private preferences. */
class HostRepository(context: Context) {
    private val store = JsonListStore(context, "hosts", "hosts", Host::id, Host::toJson) { Host.fromJson(it) }
    val hosts: StateFlow<List<Host>> = store.items

    fun get(id: String): Host? = store.get(id)

    fun save(host: Host) = store.upsert(host)

    fun delete(id: String) = store.delete(id)

    /** Re-seal passwords sealed by earlier versions ([Sealer.reseal]). True if there were any. */
    fun reseal(): Boolean {
        var found = false
        store.update { list ->
            found = list.any { h -> h.sealedPassword?.let(Sealer::isLegacy) == true }
            if (found) list.map { h -> h.copy(sealedPassword = h.sealedPassword?.let(Sealer::reseal)) } else list
        }
        return found
    }
}
