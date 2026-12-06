package io.github.jedipunkz.comlink.data

import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Encrypts the app's secrets (private keys, passwords) with AES-256-GCM under
 * a key that lives in Android Keystore and cannot be exported. Only the
 * ciphertext is stored.
 *
 * The key is usable only while the device is unlocked (Android 9+; #42).
 * Secrets sealed by earlier versions used an unrestricted key; they have no
 * [PREFIX], stay readable, and are re-sealed by [reseal] at start.
 */
object Sealer {
    private const val KEYSTORE = "AndroidKeyStore"
    /** Unrestricted key of earlier versions; deleted once nothing uses it. */
    private const val LEGACY_ALIAS = "comlink-device-key"
    private const val ALIAS = "comlink-sealer-v2"
    /** Marks a secret sealed with [ALIAS]. Not Base64, so no clash with old ones. */
    private const val PREFIX = "v2:"
    private const val TRANSFORMATION = "AES/GCM/NoPadding"
    private const val IV_BYTES = 12
    private const val TAG_BITS = 128

    fun seal(plain: String): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key())
        val sealed = cipher.iv + cipher.doFinal(plain.toByteArray(Charsets.UTF_8))
        return PREFIX + Base64.encodeToString(sealed, Base64.NO_WRAP)
    }

    fun open(sealed: String): String {
        val legacy = isLegacy(sealed)
        val data = Base64.decode(sealed.removePrefix(PREFIX), Base64.NO_WRAP)
        val key = if (legacy) legacyKey() ?: error("the key that sealed this secret is gone") else key()
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_BITS, data, 0, IV_BYTES))
        return String(cipher.doFinal(data, IV_BYTES, data.size - IV_BYTES), Charsets.UTF_8)
    }

    /** Sealed by an earlier version, with the unrestricted key. */
    fun isLegacy(sealed: String): Boolean = !sealed.startsWith(PREFIX)

    /** [sealed] under the current key: unchanged if it already is. */
    fun reseal(sealed: String): String = if (isLegacy(sealed)) seal(open(sealed)) else sealed

    /** Delete the unrestricted key. Call only when no legacy secret is left. */
    @Synchronized
    fun deleteLegacyKey() {
        val store = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        if (store.containsAlias(LEGACY_ALIAS)) store.deleteEntry(LEGACY_ALIAS)
    }

    @Synchronized
    private fun legacyKey(): SecretKey? {
        val store = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        return store.getKey(LEGACY_ALIAS, null) as? SecretKey
    }

    @Synchronized
    private fun key(): SecretKey {
        val store = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
        // Not usable while the device is locked: comlink only connects from
        // the foreground UI, and keys already in use stay in memory.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) spec.setUnlockedDeviceRequired(true)
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
        generator.init(spec.build())
        return generator.generateKey()
    }
}
