package org.bytekeeper.spenben

import android.content.Context
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

class AuthException : IOException("The server rejects the token. Check the server settings.")

/**
 * Receipts on the phone. `receipts/<name>.jpg` is a photo not yet uploaded; the server's
 * last answer about it is in `receipts/<name>.json`. The photo is deleted once uploaded.
 */
object Receipts {
    class Entry(val name: String, val photo: File, val state: JSONObject?) {
        val waiting get() = photo.exists()
        val pending get() = state?.optString("status") == "pending"
    }

    fun dir(ctx: Context) = File(ctx.filesDir, "receipts").apply { mkdirs() }

    fun list(ctx: Context): List<Entry> {
        val dir = dir(ctx)
        val files = dir.listFiles().orEmpty().filter { it.extension == "jpg" || it.extension == "json" }
        return files.map { it.nameWithoutExtension }.distinct().sortedDescending().map { name ->
            val state = File(dir, "$name.json").takeIf { it.exists() }?.let { JSONObject(it.readText()) }
            Entry(name, File(dir, "$name.jpg"), state)
        }
    }

    fun upload(ctx: Context, entry: Entry) {
        saveState(ctx, entry.name, request(ctx, "POST", "/receipts", entry.photo))
        entry.photo.delete()
    }

    fun refreshPending(ctx: Context) {
        for (entry in list(ctx).filter { it.pending }) {
            val id = entry.state!!.getString("id")
            saveState(ctx, entry.name, request(ctx, "GET", "/receipts/$id", null))
        }
    }

    private fun saveState(ctx: Context, name: String, state: JSONObject) {
        // Write and rename, so a crash never leaves half a file that list() can't parse.
        val tmp = File(dir(ctx), "$name.json.tmp")
        tmp.writeText(state.toString())
        tmp.renameTo(File(dir(ctx), "$name.json"))
    }

    private fun request(ctx: Context, method: String, path: String, photo: File?): JSONObject {
        val settings = Settings(ctx)
        val conn = URL(settings.url.trimEnd('/') + path).openConnection() as HttpURLConnection
        try {
            conn.requestMethod = method
            conn.connectTimeout = 10_000
            conn.readTimeout = 30_000
            conn.setRequestProperty("Authorization", "Bearer ${settings.token}")
            if (photo != null) {
                conn.doOutput = true
                conn.setRequestProperty("Content-Type", "image/jpeg")
                conn.setFixedLengthStreamingMode(photo.length())
                conn.outputStream.use { out -> photo.inputStream().use { it.copyTo(out) } }
            }
            when (conn.responseCode) {
                in 200..299 -> return JSONObject(conn.inputStream.bufferedReader().readText())
                401 -> throw AuthException()
                else -> throw IOException("Server answered ${conn.responseCode}")
            }
        } finally {
            conn.disconnect()
        }
    }
}

class Settings(ctx: Context) {
    private val prefs = ctx.getSharedPreferences("settings", Context.MODE_PRIVATE)

    var url: String
        get() = prefs.getString("url", "")!!
        set(value) = prefs.edit().putString("url", value.trim()).apply()

    var token: String
        get() = prefs.getString("token", "")!!
        set(value) = prefs.edit().putString("token", value.trim()).apply()

    /** Why uploads don't get through, shown on the main screen. */
    var problem: String?
        get() = prefs.getString("problem", null)
        set(value) = prefs.edit().putString("problem", value).apply()

    val complete get() = url.isNotEmpty() && token.isNotEmpty()
}
