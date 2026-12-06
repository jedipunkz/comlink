package io.github.jedipunkz.comlink.data

import android.content.Context
import android.os.Build
import java.io.File
import uniffi.comlink_ffi.generateEd25519Key
import uniffi.comlink_ffi.publicKeyOf

/**
 * The device's SSH key (DESIGN.md §4.4). Only the private key is stored,
 * sealed ([Sealer]), in one file replaced atomically; the public key is
 * derived from it, so the two always belong together (#41). All access is
 * synchronized, so a key is created at most once.
 */
class DeviceKey(context: Context) {
    private val file = File(context.filesDir, "device_key.enc")
    /** Public key file written by earlier versions; no longer read. */
    private val legacyPublicFile = File(context.filesDir, "device_key.pub")
    private var cachedPublicKey: String? = null

    /** `ssh-ed25519 AAAA... comlink-<device>`, creating the key if needed. */
    @Synchronized
    fun publicKey(): String =
        cachedPublicKey ?: publicKeyOf(privateKeyLocked()).trim().also { cachedPublicKey = it }

    /** The decrypted private key, creating the key if needed. */
    @Synchronized
    fun privateKey(): String = privateKeyLocked()

    /** Replace the key. Servers must be given the new public key. */
    @Synchronized
    fun generate() {
        create()
    }

    /** Re-seal a key sealed by an earlier version ([Sealer.reseal]). True if it was. */
    @Synchronized
    fun reseal(): Boolean {
        if (!file.exists()) return false
        val sealed = file.readText()
        if (!Sealer.isLegacy(sealed)) return false
        writeAtomically(file, Sealer.reseal(sealed))
        return true
    }

    private fun privateKeyLocked(): String {
        if (!file.exists()) create()
        return Sealer.open(file.readText())
    }

    private fun create() {
        val comment = "comlink-" + Build.MODEL.replace(Regex("[^A-Za-z0-9._-]"), "")
        val key = generateEd25519Key(comment)
        writeAtomically(file, Sealer.seal(key.privateKeyOpenssh))
        cachedPublicKey = key.publicKeyOpenssh.trim()
        legacyPublicFile.delete()
    }

    private fun writeAtomically(target: File, text: String) {
        val tmp = File(target.parentFile, target.name + ".tmp")
        tmp.writeText(text)
        if (!tmp.renameTo(target)) error("cannot write ${target.name}")
    }
}
