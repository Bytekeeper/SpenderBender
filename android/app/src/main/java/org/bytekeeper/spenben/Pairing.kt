package org.bytekeeper.spenben

import android.graphics.BitmapFactory
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import org.json.JSONObject
import java.io.File

/** Reads the QR code that `spenben pair` shows: {"url": ..., "token": ..., "pin": ...}. */
object Pairing {
    fun read(photo: File): JSONObject? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(photo.path, bounds)
        // Full camera resolution only makes decoding slow.
        val sample = maxOf(1, maxOf(bounds.outWidth, bounds.outHeight) / 2000)
        val bitmap = BitmapFactory.decodeFile(
            photo.path, BitmapFactory.Options().apply { inSampleSize = sample }
        ) ?: return null
        val pixels = IntArray(bitmap.width * bitmap.height)
        bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
        val image = BinaryBitmap(HybridBinarizer(RGBLuminanceSource(bitmap.width, bitmap.height, pixels)))
        // The terminal shows the code light on dark.
        val hints = mapOf(DecodeHintType.TRY_HARDER to true, DecodeHintType.ALSO_INVERTED to true)
        val text = try {
            QRCodeReader().decode(image, hints).text
        } catch (e: Exception) {
            return null
        }
        return try {
            JSONObject(text).takeIf { it.has("url") && it.has("token") && it.has("pin") }
        } catch (e: org.json.JSONException) {
            null
        }
    }
}
