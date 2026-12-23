package org.bytekeeper.spenben

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.GlobalHistogramBinarizer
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
        var bitmap = BitmapFactory.decodeFile(
            photo.path, BitmapFactory.Options().apply { inSampleSize = sample }
        ) ?: return null
        var text = decode(bitmap)
        // A code that fills the photo, or one with screen stripes, is only readable when smaller.
        repeat(2) {
            if (text == null) {
                bitmap = Bitmap.createScaledBitmap(bitmap, bitmap.width / 2, bitmap.height / 2, true)
                text = decode(bitmap)
            }
        }
        return try {
            JSONObject(text ?: return null).takeIf { it.has("url") && it.has("token") && it.has("pin") }
        } catch (e: org.json.JSONException) {
            null
        }
    }

    private fun decode(bitmap: Bitmap): String? {
        val pixels = IntArray(bitmap.width * bitmap.height)
        bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
        val photo = RGBLuminanceSource(bitmap.width, bitmap.height, pixels)
        val hints = mapOf(DecodeHintType.TRY_HARDER to true)
        // The terminal shows the code light on dark.
        for (source in listOf(photo, photo.invert())) {
            for (binarizer in listOf(HybridBinarizer(source), GlobalHistogramBinarizer(source))) {
                try {
                    return QRCodeReader().decode(BinaryBitmap(binarizer), hints).text
                } catch (e: ReaderException) {
                    continue
                }
            }
        }
        return null
    }
}
