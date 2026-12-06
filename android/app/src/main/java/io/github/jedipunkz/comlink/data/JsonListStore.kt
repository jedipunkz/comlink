package io.github.jedipunkz.comlink.data

import android.content.Context
import android.util.Log
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/**
 * A list of items kept as one JSON array in the app's private preferences,
 * mirrored in [items] (#43). Changes are serialized, so concurrent updates
 * from different threads do not lose writes.
 *
 * Loading is tolerant: an entry that cannot be read is skipped and logged;
 * a value that is not a JSON array at all is kept under `<key>.unreadable`
 * and the list starts empty, instead of crashing the app at start.
 */
class JsonListStore<T>(
    context: Context,
    prefsName: String,
    private val key: String,
    private val id: (T) -> String,
    private val toJson: (T) -> JSONObject,
    private val fromJson: (JSONObject) -> T,
) {
    private val prefs = context.getSharedPreferences(prefsName, Context.MODE_PRIVATE)
    private val _items = MutableStateFlow(load())
    val items: StateFlow<List<T>> = _items

    fun get(id: String): T? = _items.value.find { this.id(it) == id }

    /** Replace the item with the same ID, or add it at the end. */
    fun upsert(item: T) = update { list ->
        val i = list.indexOfFirst { id(it) == id(item) }
        if (i >= 0) list.toMutableList().also { it[i] = item } else list + item
    }

    fun delete(id: String) = update { list -> list.filterNot { this.id(it) == id } }

    /** Apply [change] to the current list and store the result if it differs. */
    @Synchronized
    fun update(change: (List<T>) -> List<T>) {
        val old = _items.value
        val new = change(old)
        if (new == old) return
        val array = JSONArray()
        new.forEach { array.put(toJson(it)) }
        prefs.edit().putString(key, array.toString()).apply()
        _items.value = new
    }

    private fun load(): List<T> {
        val json = prefs.getString(key, null) ?: return emptyList()
        val array = try {
            JSONArray(json)
        } catch (e: JSONException) {
            Log.e(TAG, "$key is unreadable; kept as $key.unreadable, starting empty", e)
            prefs.edit().putString("$key.unreadable", json).remove(key).apply()
            return emptyList()
        }
        return (0 until array.length()).mapNotNull { i ->
            try {
                fromJson(array.getJSONObject(i))
            } catch (e: JSONException) {
                Log.e(TAG, "skipping unreadable entry $i of $key", e)
                null
            }
        }
    }

    private companion object {
        const val TAG = "comlink"
    }
}
