package io.github.jedipunkz.comlink

import android.app.Application
import android.util.Log
import io.github.jedipunkz.comlink.conn.Connections
import io.github.jedipunkz.comlink.data.DeviceKey
import io.github.jedipunkz.comlink.data.HostRepository
import io.github.jedipunkz.comlink.data.KeyRepository
import io.github.jedipunkz.comlink.data.Sealer
import io.github.jedipunkz.comlink.data.TerminalSettingsRepository
import java.io.File
import kotlin.concurrent.thread

class ComlinkApp : Application() {
    lateinit var hosts: HostRepository
        private set
    lateinit var deviceKey: DeviceKey
        private set
    lateinit var keys: KeyRepository
        private set
    lateinit var connections: Connections
        private set
    lateinit var terminalSettings: TerminalSettingsRepository
        private set

    override fun onCreate() {
        super.onCreate()
        hosts = HostRepository(this)
        deviceKey = DeviceKey(this)
        keys = KeyRepository(this)
        terminalSettings = TerminalSettingsRepository(this)
        connections = Connections(deviceKey, keys, File(filesDir, "known_hosts").absolutePath)
        thread(name = "reseal") { resealSecrets() }
    }

    /**
     * Move secrets sealed by earlier versions to the restricted key (#42).
     * The old key is deleted at a later start that finds none left: a form
     * opened before re-sealing may still save an old secret once. Fails
     * while the device is locked; tried again at the next start.
     */
    private fun resealSecrets() {
        try {
            // `or`, not `||`: every store is re-sealed.
            val found = deviceKey.reseal() or keys.reseal() or hosts.reseal()
            if (!found) Sealer.deleteLegacyKey()
        } catch (e: Exception) {
            Log.w("comlink", "re-sealing secrets failed; trying again at the next start", e)
        }
    }
}
