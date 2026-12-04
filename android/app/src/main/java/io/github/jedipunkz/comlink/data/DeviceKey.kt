package io.github.jedipunkz.comlink.data

import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import uniffi.comlink_ffi.generateEd25519Key

/**
 * The device's SSH key (DESIGN.md §4.4).
 *
 * The OpenSSH private key is encrypted with AES-GCM under a key that lives
 * in Android Keystore and cannot be exported, and only the ciphertext is
 * written to the app's private storage.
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
        val data = Base64.decode(file.readText(), Base64.NO_WRAP)
        val iv = data.copyOfRange(0, IV_BYTES)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, keystoreKey(), GCMParameterSpec(TAG_BITS, iv))
        return String(cipher.doFinal(data, IV_BYTES, data.size - IV_BYTES), Charsets.UTF_8)
    }

    /** Replace the key. Servers must be given the new public key. */
    @Synchronized
    fun generate() {
        val comment = "comlink-" + Build.MODEL.replace(Regex("[^A-Za-z0-9._-]"), "")
        val key = generateEd25519Key(comment)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, keystoreKey())
        val sealed = cipher.iv + cipher.doFinal(key.privateKeyOpenssh.toByteArray(Charsets.UTF_8))
        writeAtomically(file, Base64.encodeToString(sealed, Base64.NO_WRAP))
        writeAtomically(publicFile, key.publicKeyOpenssh + "\n")
    }

    private fun writeAtomically(target: File, text: String) {
        val tmp = File(target.parentFile, target.name + ".tmp")
        tmp.writeText(text)
        if (!tmp.renameTo(target)) error("cannot write ${target.name}")
    }

    private fun keystoreKey(): SecretKey {
        val store = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
        generator.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    private companion object {
        const val KEYSTORE = "AndroidKeyStore"
        const val ALIAS = "comlink-device-key"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val IV_BYTES = 12
        const val TAG_BITS = 128
    }
}
