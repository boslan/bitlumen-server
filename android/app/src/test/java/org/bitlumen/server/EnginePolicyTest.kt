package org.bitlumen.server

import android.app.Service
import android.content.ComponentCallbacks2
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class EnginePolicyTest {
    @Test
    fun wakeLocksHeldOnlyWhileRunningWithActiveStreams() {
        assertFalse(EnginePolicy.shouldHoldWakeLocks(running = false, activeStreams = 0))
        assertFalse(EnginePolicy.shouldHoldWakeLocks(running = false, activeStreams = 2))
        assertFalse(EnginePolicy.shouldHoldWakeLocks(running = true, activeStreams = 0))
        assertTrue(EnginePolicy.shouldHoldWakeLocks(running = true, activeStreams = 1))
    }

    @Test
    fun queryStatusStartModeStickyOnlyWhileRunning() {
        assertEquals(Service.START_NOT_STICKY, EnginePolicy.startModeForQueryStatus(running = false))
        assertEquals(Service.START_STICKY, EnginePolicy.startModeForQueryStatus(running = true))
    }

    @Test
    fun wakeLockRenewedOnInitialAcquireAndAfterThirtyMinutes() {
        val thirtyMinMs = 30 * 60 * 1000L

        assertFalse(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = false,
                nowMs = thirtyMinMs,
                lastAcquireMs = 0L,
                activeStreams = 0
            )
        )
        assertFalse(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = thirtyMinMs * 2,
                lastAcquireMs = 0L,
                activeStreams = -1
            )
        )
        assertTrue(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = false,
                nowMs = 1_000L,
                lastAcquireMs = 0L,
                activeStreams = 1
            )
        )
        assertFalse(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = 5_000L,
                lastAcquireMs = 5_000L,
                activeStreams = 1
            )
        )
        assertFalse(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = 5_000L + thirtyMinMs - 1L,
                lastAcquireMs = 5_000L,
                activeStreams = 2
            )
        )
        assertTrue(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = 5_000L + thirtyMinMs,
                lastAcquireMs = 5_000L,
                activeStreams = 1
            )
        )
        assertTrue(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = 5_000L + thirtyMinMs + 60_000L,
                lastAcquireMs = 5_000L,
                activeStreams = 1
            )
        )
        assertFalse(
            EnginePolicy.shouldRenewWakeLock(
                isHeld = true,
                nowMs = 1_000L,
                lastAcquireMs = 5_000L,
                activeStreams = 1
            )
        )
    }

    @Test
    fun trimMemoryMapsLevelsCorrectly() {
        assertEquals(false, EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW))
        assertEquals(true, EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL))
        assertEquals(true, EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_BACKGROUND))
        assertEquals(true, EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_COMPLETE))
        assertNull(EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN))
        assertNull(EnginePolicy.trimAggressiveForLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE))
    }
}
