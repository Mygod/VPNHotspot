package be.mygod.vpnhotspot.util

import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class BinderCallbackFlowTest {
    @Test
    fun releasesProducerWhenCollectionEnds() = runBlocking {
        var callbackScope: BinderCallbackScope<Int>? = null
        var unregistered = false
        assertEquals(1, binderCallbackFlow("test") {
            callbackScope = this
            push(1)
            return@binderCallbackFlow { unregistered = true }
        }.first())
        assertTrue(unregistered)
        val lateScope = callbackScope!!
        assertNull(lateScope.scope)
        assertFalse(lateScope.push(2))
        lateScope.finish(3)
        lateScope.finish()
    }
}
