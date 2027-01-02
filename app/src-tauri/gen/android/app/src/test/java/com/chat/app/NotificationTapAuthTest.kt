package com.chat.app

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NotificationTapAuthTest {
  private val key = ByteArray(32) { it.toByte() }

  @Test
  fun tokenAuthenticatesTheExactConversationAndAccount() {
    val token = NotificationTapAuth.tag(key, "abc", "def")
    assertTrue(NotificationTapAuth.matches(key, "abc", "def", token))
    assertFalse(NotificationTapAuth.matches(key, "different", "def", token))
    assertFalse(NotificationTapAuth.matches(key, "abc", "other-server-account", token))
    assertFalse(NotificationTapAuth.matches(key, "ab", "cdef", token))
  }

  @Test
  fun tokenFromAnotherKeyOrTruncatedTokenDoesNotAuthenticate() {
    val foreign = NotificationTapAuth.tag(ByteArray(32) { 9 }, "abc", "def")
    val truncated = NotificationTapAuth.tag(key, "abc", "def").copyOf(12)
    assertFalse(NotificationTapAuth.matches(key, "abc", "def", foreign))
    assertFalse(NotificationTapAuth.matches(key, "abc", "def", truncated))
  }

  @Test
  fun tokenAuthenticatesExactMessageIdWhenPresent() {
    val token = NotificationTapAuth.tag(key, "conv-1", "acct-1", "msg-1")
    assertTrue(NotificationTapAuth.matches(key, "conv-1", "acct-1", token, "msg-1"))
    assertFalse(NotificationTapAuth.matches(key, "conv-1", "acct-1", token, "msg-2"))
    assertFalse(NotificationTapAuth.matches(key, "conv-1", "acct-1", token, null))
    val plain = NotificationTapAuth.tag(key, "conv-1", "acct-1")
    assertFalse(NotificationTapAuth.matches(key, "conv-1", "acct-1", plain, "msg-1"))
  }

  @Test
  fun tokenSeparatesPrefixAndEmptyFieldBoundaries() {
    val abC = NotificationTapAuth.tag(key, "ab", "c")
    val aBc = NotificationTapAuth.tag(key, "a", "bc")
    assertFalse(abC.contentEquals(aBc))
    assertFalse(NotificationTapAuth.matches(key, "a", "bc", abC))

    val emptyMsg = NotificationTapAuth.tag(key, "a", "bc", "")
    val nullMsg = NotificationTapAuth.tag(key, "a", "bc", null)
    assertFalse(emptyMsg.contentEquals(nullMsg))
    assertFalse(NotificationTapAuth.matches(key, "a", "bc", emptyMsg, null))
    assertFalse(NotificationTapAuth.matches(key, "a", "bc", nullMsg, ""))

    val nullWithTrailingZero = NotificationTapAuth.tag(key, "a", "b\u0000", null)
    val splitMsg = NotificationTapAuth.tag(key, "a", "b", "")
    assertFalse(nullWithTrailingZero.contentEquals(splitMsg))
  }
}
