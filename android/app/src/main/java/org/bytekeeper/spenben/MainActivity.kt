package org.bytekeeper.spenben

import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.View
import android.view.ViewGroup
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

class MainActivity : AppCompatActivity() {
    /** Name of the photo the camera app is taking; survives the activity being recreated. */
    private var photoName: String? = null
    private lateinit var adapter: ArrayAdapter<Receipts.Entry>
    private val handler = Handler(Looper.getMainLooper())
    // The uploader runs in the background and only writes files, so the list just rereads them.
    private val reload = object : Runnable {
        override fun run() {
            show()
            handler.postDelayed(this, 2_000)
        }
    }
    private val camera = registerForActivityResult(ActivityResultContracts.TakePicture()) { taken ->
        photoTaken(taken)
    }
    private val scanner = registerForActivityResult(ActivityResultContracts.TakePicture()) { taken ->
        qrTaken(taken)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        ViewCompat.setOnApplyWindowInsetsListener(findViewById(R.id.root)) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            insets
        }
        photoName = savedInstanceState?.getString("photo")
        adapter = object : ArrayAdapter<Receipts.Entry>(
            this, android.R.layout.simple_list_item_2, android.R.id.text1
        ) {
            override fun getView(position: Int, convertView: View?, parent: ViewGroup): View {
                val view = super.getView(position, convertView, parent)
                val entry = getItem(position)!!
                view.findViewById<TextView>(android.R.id.text1).text = takenAt(entry.name)
                view.findViewById<TextView>(android.R.id.text2).text = describe(entry)
                return view
            }
        }
        findViewById<ListView>(R.id.receipts).adapter = adapter
        findViewById<Button>(R.id.take_photo).setOnClickListener { takePhoto() }
        findViewById<Button>(R.id.settings).setOnClickListener { editSettings() }
        // Opening the app is for taking a photo; going back from the camera shows the list.
        if (savedInstanceState == null) {
            if (Settings(this).complete) takePhoto() else editSettings()
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString("photo", photoName)
    }

    override fun onResume() {
        super.onResume()
        handler.post(reload)
        if (Receipts.list(this).any { it.waiting || it.pending }) UploadWorker.start(this)
    }

    override fun onPause() {
        super.onPause()
        handler.removeCallbacks(reload)
    }

    private fun takePhoto() {
        val name = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.ROOT).format(Date())
        val file = File(File(filesDir, "incoming").apply { mkdirs() }, "$name.jpg")
        photoName = name
        camera.launch(FileProvider.getUriForFile(this, "$packageName.photos", file))
    }

    private fun photoTaken(taken: Boolean) {
        val name = photoName ?: return
        photoName = null
        val file = File(File(filesDir, "incoming"), "$name.jpg")
        if (taken && file.length() > 0) {
            file.renameTo(File(Receipts.dir(this), "$name.jpg"))
            UploadWorker.start(this)
        } else {
            file.delete()
        }
        show()
    }

    private fun show() {
        adapter.clear()
        adapter.addAll(Receipts.list(this))
        val problem = findViewById<TextView>(R.id.problem)
        val text = Settings(this).problem
        problem.text = text
        problem.visibility = if (text == null) View.GONE else View.VISIBLE
    }

    private fun qrFile() = File(File(filesDir, "incoming").apply { mkdirs() }, "pairing.jpg")

    private fun scanQr() {
        scanner.launch(FileProvider.getUriForFile(this, "$packageName.photos", qrFile()))
    }

    private fun qrTaken(taken: Boolean) {
        val pairing = if (taken) Pairing.read(qrFile()) else null
        qrFile().delete()
        if (pairing == null) {
            if (taken) {
                AlertDialog.Builder(this)
                    .setMessage("No pairing code found. Photograph the whole QR code from `spenben pair`.")
                    .setPositiveButton("OK", null)
                    .show()
            }
            return
        }
        val settings = Settings(this)
        settings.url = pairing.getString("url")
        settings.token = pairing.getString("token")
        settings.pin = pairing.getString("pin")
        settings.problem = null
        UploadWorker.start(this)
        show()
    }

    private fun editSettings() {
        val settings = Settings(this)
        val url = EditText(this).apply {
            hint = "https://192.168.1.10:8080"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            setText(settings.url)
        }
        val token = EditText(this).apply {
            hint = "Token (SPENBEN_TOKEN on the server)"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            setText(settings.token)
        }
        val pin = EditText(this).apply {
            hint = "Certificate pin (empty for a certificate from an authority)"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            setText(settings.pin)
        }
        val form = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 16, 48, 0)
            addView(url)
            addView(token)
            addView(pin)
        }
        AlertDialog.Builder(this)
            .setTitle("Server")
            .setView(form)
            .setPositiveButton("Save") { _, _ ->
                settings.url = url.text.toString()
                settings.token = token.text.toString()
                settings.pin = pin.text.toString()
                settings.problem = null
                UploadWorker.start(this)
            }
            .setNeutralButton("Scan QR code") { _, _ -> scanQr() }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun takenAt(name: String): String {
        val date = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.ROOT).parse(name) ?: return name
        return SimpleDateFormat("EEE dd.MM. HH:mm", Locale.getDefault()).format(date)
    }

    private fun describe(entry: Receipts.Entry): String {
        val state = entry.state ?: return "Waiting for upload"
        fun text(key: String) = if (state.isNull(key)) null else state.getString(key)
        val total = if (state.isNull("total_cents")) "no total"
        else String.format(Locale.GERMANY, "%.2f €", state.getLong("total_cents") / 100.0)
        val summary = "${text("shop")} · $total · ${state.optInt("items")} items"
        return when (state.optString("status")) {
            "pending" -> "Uploaded, being read"
            "ok" -> summary
            "unbalanced" -> "$summary · items don't add up to the total: retake the photo flat and well lit"
            else -> "Not readable: ${text("error")}"
        }
    }
}
