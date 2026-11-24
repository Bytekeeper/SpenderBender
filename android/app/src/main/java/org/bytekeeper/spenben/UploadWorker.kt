package org.bytekeeper.spenben

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Uploads waiting photos, then asks the server for the results. Android retries it when it fails. */
class UploadWorker(ctx: Context, params: WorkerParameters) : Worker(ctx, params) {
    override fun doWork(): Result {
        val ctx = applicationContext
        val settings = Settings(ctx)
        if (!settings.complete) return Result.failure()
        // The token goes over plain HTTP, which is only safe inside the WireGuard tunnel.
        if (!vpnIsUp(ctx)) {
            settings.problem = "Waiting for the VPN"
            return Result.retry()
        }
        return try {
            Receipts.list(ctx).filter { it.waiting }.forEach { Receipts.upload(ctx, it) }
            settings.problem = null
            // Reading takes a few seconds; anything slower is fetched the next time the app opens.
            for (attempt in 1..12) {
                Thread.sleep(5_000)
                Receipts.refreshPending(ctx)
                if (Receipts.list(ctx).none { it.pending }) break
            }
            Result.success()
        } catch (e: AuthException) {
            settings.problem = e.message
            Result.failure()
        } catch (e: IOException) {
            settings.problem = "Server not reachable: ${e.message}"
            Result.retry()
        }
    }

    companion object {
        fun start(ctx: Context) {
            val request = OneTimeWorkRequestBuilder<UploadWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .setBackoffCriteria(BackoffPolicy.LINEAR, 30, TimeUnit.SECONDS)
                .build()
            // Replacing a running upload is harmless: the server recognizes a photo sent twice.
            WorkManager.getInstance(ctx).enqueueUniqueWork("upload", ExistingWorkPolicy.REPLACE, request)
        }

        @Suppress("DEPRECATION") // allNetworks is the simple way to see a split-tunnel VPN too.
        private fun vpnIsUp(ctx: Context): Boolean {
            val cm = ctx.getSystemService(ConnectivityManager::class.java)
            return cm.allNetworks.any {
                cm.getNetworkCapabilities(it)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
            }
        }
    }
}
