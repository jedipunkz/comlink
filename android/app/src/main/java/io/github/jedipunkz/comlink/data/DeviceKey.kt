package io.github.jedipunkz.comlink.data

import android.content.Context
import android.os.Build
import java.io.File
import uniffi.comlink_ffi.generateEd25519Key

/**
 * The device's SSH key (DESIGN.md §4.4). The private key is stored sealed
 * ([Sealer]).
 */
class DeviceKey(context: Context) {
    private val file = File(context.filesDir, "device_key.enc")
    private val publicFile = File(context.filesDir, "device_key.pub")

    val exists: Boolean get() = file.exists() && publicFile.exists()

    /** `ssh-ed25519 AAAA... comlink-<device>`, creating the key if needed. */
    fun publicKey(): String {
        if (!exists) generate()
        return publicFile.readText().trim()
    }

    /** The decrypted private key, creating the key if needed. */
    fun privateKey(): String {
        if (!exists) generate()
        return Sealer.open(file.readText())
    }

    /** Replace the key. Servers must be given the new public key. */
    @Synchronized
    fun generate() {
        val comment = "comlink-" + Build.MODEL.replace(Regex("[^A-Za-z0-9._-]"), "")
        val key = generateEd25519Key(comment)
        writeAtomically(file, Sealer.seal(key.privateKeyOpenssh))
        writeAtomically(publicFile, key.publicKeyOpenssh + "\n")
    }

    private fun writeAtomically(target: File, text: String) {
        val tmp = File(target.parentFile, target.name + ".tmp")
        tmp.writeText(text)
        if (!tmp.renameTo(target)) error("cannot write ${target.name}")
    }
}
