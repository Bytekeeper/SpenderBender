package org.bytekeeper.spenben

import android.content.Context
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.Inet6Address
import java.net.InetAddress
import java.net.URL
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLHandshakeException
import javax.net.ssl.SSLSocketFactory
import javax.net.ssl.X509TrustManager

/** The settings are wrong; trying again won't help until they change. */
class SettingsException(message: String) : IOException(message)

private class PinMismatch : CertificateException("Not the paired server certificate")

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
        val url = URL(settings.url.trimEnd('/') + path)
        // Without TLS, anyone on the way can read the token and the photos.
        if (url.protocol == "http" && !InetAddress.getAllByName(url.host).all(::isPrivate)) {
            throw SettingsException(
                "http:// is only allowed to a server in the home network or VPN. Use https:// or a private address."
            )
        }
        val conn = url.openConnection() as HttpURLConnection
        if (conn is HttpsURLConnection && settings.pin.isNotEmpty()) {
            conn.sslSocketFactory = pinned(settings.pin)
            // The pin identifies the server, whatever name or address it is reached by.
            conn.hostnameVerifier = javax.net.ssl.HostnameVerifier { _, _ -> true }
        }
        try {
            // A redirect would send the token to a server that wasn't checked.
            conn.instanceFollowRedirects = false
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
            val code = try {
                conn.responseCode
            } catch (e: SSLHandshakeException) {
                if (generateSequence<Throwable>(e) { it.cause }.none { it is PinMismatch }) throw e
                throw SettingsException("The server's certificate changed. Scan its QR code again.")
            }
            when (code) {
                in 200..299 -> return JSONObject(conn.inputStream.bufferedReader().readText())
                401 -> throw SettingsException("The server rejects the token. Check the server settings.")
                else -> throw IOException("Server answered $code")
            }
        } finally {
            conn.disconnect()
        }
    }

    /**
     * Trusts only the certificate whose SHA-256 is [pin]. Home servers have no domain name,
     * so no certificate authority can vouch for them; pairing by QR code does instead.
     */
    private fun pinned(pin: String): SSLSocketFactory {
        val trust = object : X509TrustManager {
            override fun checkClientTrusted(chain: Array<X509Certificate>, authType: String) =
                throw CertificateException()

            override fun checkServerTrusted(chain: Array<X509Certificate>, authType: String) {
                val hash = MessageDigest.getInstance("SHA-256").digest(chain[0].encoded)
                if (hash.joinToString("") { "%02x".format(it) } != pin) throw PinMismatch()
            }

            override fun getAcceptedIssuers() = arrayOf<X509Certificate>()
        }
        return SSLContext.getInstance("TLS").apply { init(null, arrayOf(trust), null) }.socketFactory
    }

    /** Addresses only reachable in the home network, through a VPN, or on the phone itself. */
    private fun isPrivate(addr: InetAddress) =
        addr.isSiteLocalAddress || addr.isLoopbackAddress || addr.isLinkLocalAddress ||
            (addr is Inet6Address && (addr.address[0].toInt() and 0xfe) == 0xfc)
}

class Settings(ctx: Context) {
    private val prefs = ctx.getSharedPreferences("settings", Context.MODE_PRIVATE)

    var url: String
        get() = prefs.getString("url", "")!!
        set(value) = prefs.edit().putString("url", value.trim()).apply()

    var token: String
        get() = prefs.getString("token", "")!!
        set(value) = prefs.edit().putString("token", value.trim()).apply()

    /** SHA-256 of the server's own certificate in hex; empty for a certificate from an authority. */
    var pin: String
        get() = prefs.getString("pin", "")!!
        set(value) = prefs.edit().putString("pin", value.trim().lowercase()).apply()

    /** Why uploads don't get through, shown on the main screen. */
    var problem: String?
        get() = prefs.getString("problem", null)
        set(value) = prefs.edit().putString("problem", value).apply()

    val complete get() = url.isNotEmpty() && token.isNotEmpty()
}
