package io.github.jedipunkz.comlink

import android.app.Application
import io.github.jedipunkz.comlink.conn.Connections
import io.github.jedipunkz.comlink.data.DeviceKey
import io.github.jedipunkz.comlink.data.HostRepository
import io.github.jedipunkz.comlink.data.KeyRepository
import io.github.jedipunkz.comlink.data.TerminalSettingsRepository
import java.io.File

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
    }
}
