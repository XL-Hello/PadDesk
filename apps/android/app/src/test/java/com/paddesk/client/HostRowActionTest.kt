package com.paddesk.client

import org.junit.Assert.assertEquals
import org.junit.Test

class HostRowActionTest {
    private val hostId = "0123456789abcdef"
    private val address = "192.168.1.20:47890"
    private val active = ActiveSessionMeta(hostId, "Desk", address, isUsb = false)

    @Test fun idleConnects() {
        assertEquals(HostRowAction.Connect, resolveHostRowAction(hostId, address, null, null))
    }

    @Test fun matchingAttemptCancelsByIdOrManualAddress() {
        assertEquals(
            HostRowAction.Cancel,
            resolveHostRowAction(hostId, address, active, LanTarget("192.168.1.21:47890", hostId.uppercase())),
        )
        assertEquals(
            HostRowAction.Cancel,
            resolveHostRowAction(hostId, address, null, LanTarget("192.168.1.20", null)),
        )
    }

    @Test fun otherAttemptDoesNotCancelThisRow() {
        assertEquals(
            HostRowAction.Connect,
            resolveHostRowAction(hostId, address, null, LanTarget(address, "1123456789abcdef")),
        )
    }

    @Test fun sameLanHostDisconnectsEvenIfDiscoveredAddressChanged() {
        assertEquals(HostRowAction.Disconnect, resolveHostRowAction(hostId.uppercase(), "192.168.1.21:47890", active, null))
    }

    @Test fun sameUsbHostSwitchesToLan() {
        assertEquals(HostRowAction.Switch, resolveHostRowAction(hostId, address, active.copy(isUsb = true), null))
    }

    @Test fun differentHostSwitches() {
        assertEquals(HostRowAction.Switch, resolveHostRowAction("1123456789abcdef", address, active, null))
    }
    @Test fun switchKeepsOtherHostDisconnectActionAndTargetCancelAction() {
        val next = LanTarget("192.168.1.21:47890", "1123456789abcdef")
        assertEquals(HostRowAction.Disconnect, resolveHostRowAction(hostId, address, active, next))
        assertEquals(HostRowAction.Cancel, resolveHostRowAction(next.hostId!!, next.address, active, next))
    }
}
