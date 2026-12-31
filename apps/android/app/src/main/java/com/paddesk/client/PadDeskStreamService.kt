package com.paddesk.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.widget.Toast
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.launch

class PadDeskStreamService : Service() {
    private val scope = CoroutineScope(Dispatchers.Main)
    private var observer: Job? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "PadDesk 串流", NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this,
            0,
            StreamActivity.streamIntent(this),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle("PadDesk 正在串流")
            .setContentIntent(open)
            .setOngoing(true)
            .setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
            .build()
        try {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
            if (observer == null) {
                observer = scope.launch {
                    ActiveSessionStore.state.collect { if (it == null) stopSelf() }
                }
            }
        } catch (error: RuntimeException) {
            fail("无法启动串流前台服务")
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        fail("Android 已达到前台服务运行时限")
    }

    private fun fail(message: String) {
        val entry = ActiveSessionStore.current
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
        if (entry != null) {
            Toast.makeText(applicationContext, message, Toast.LENGTH_LONG).show()
            scope.launch(NonCancellable) { ActiveSessionStore.disconnect(entry) }
        }
    }

    override fun onDestroy() {
        observer?.cancel()
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL_ID = "paddesk-stream"
        private const val NOTIFICATION_ID = 1
    }
}
