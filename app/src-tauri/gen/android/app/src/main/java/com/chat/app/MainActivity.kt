package com.chat.app

import android.content.Intent
import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import app.tauri.plugin.Channel
import app.tauri.plugin.JSObject

class MainActivity : TauriActivity() {
  private var pendingNotification: NotificationOpen? = null
  private var notificationListener: Pair<String, Channel>? = null

  private var chatResumed = false

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    if (savedInstanceState == null) handleNotificationIntent(intent)
    // 全面屏下 WebView 会画到状态栏/导航栏/键盘底下；按系统栏和键盘让出内边距
    val root = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
      val b = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.ime())
      v.setPadding(b.left, b.top, b.right, b.bottom)
      WindowInsetsCompat.CONSUMED
    }
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    handleNotificationIntent(intent)
  }

  private fun sendNotificationOpen(channel: Channel, open: NotificationOpen) {
    if (open.messageId != null) {
      channel.send(JSObject().apply {
        put("convId", open.convId)
        put("messageId", open.messageId)
      })
    } else {
      channel.sendObject(open.convId)
    }
  }

  fun listenForNotificationOpen(account: String, channel: Channel) {
    notificationListener = account to channel
    pendingNotification?.let {
      pendingNotification = null
      if (it.account == account) sendNotificationOpen(channel, it)
    }
  }

  private fun handleNotificationIntent(intent: Intent) {
    val convId: String
    val account: String
    val messageId: String?
    val token: ByteArray
    try {
      if (intent.action != OPEN_CHAT_NOTIFICATION) return
      convId = intent.getStringExtra("convId") ?: return
      account = intent.getStringExtra("account") ?: return
      messageId = intent.getStringExtra("messageId")?.takeIf { it.isNotEmpty() }
      token = intent.getByteArrayExtra(NOTIFICATION_TAP_TOKEN) ?: return
    } catch (_: RuntimeException) {
      return
    }
    if (convId.isEmpty() || account.isEmpty() || !NotificationTapAuth.verify(this, convId, account, token, messageId)) return
    val open = NotificationOpen(convId, account, messageId)
    val listener = notificationListener
    if (listener == null) {
      pendingNotification = open
    } else if (listener.first == account) {
      sendNotificationOpen(listener.second, open)
    }
  }

  override fun onResume() {
    super.onResume()
    chatResumed = true
    ChatSystemNotification.foreground = hasWindowFocus()
  }

  override fun onPause() {
    chatResumed = false
    ChatSystemNotification.foreground = false
    super.onPause()
  }

  override fun onWindowFocusChanged(hasFocus: Boolean) {
    super.onWindowFocusChanged(hasFocus)
    ChatSystemNotification.foreground = chatResumed && hasFocus
  }
}

private data class NotificationOpen(val convId: String, val account: String, val messageId: String? = null)
