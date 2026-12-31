package com.paddesk.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PairingLinkTest {
    private val host = "192.168.1.20"
    private val address = "$host:47890"
    private val hostId = "0123456789abcdef"

    @Test fun parsesHostQrWithSixteenHexDigits() {
        assertEquals(LanTarget(address, hostId, "Office"), parsePairingLink("paddesk://$address?id=$hostId&name=Office"))
        assertEquals(LanTarget(address, hostId), parsePairingLink("  PADDESK://$address?id=${hostId.uppercase()}  "))
    }

    @Test fun decodesTheNameAfterSplittingQueryParameters() {
        val uri = "paddesk://$address?name=%E5%B7%A5%E4%BD%8D%20A%2BB%26C&id=$hostId"
        assertEquals(LanTarget(address, hostId, "工位 A+B&C"), parsePairingLink(uri))
        assertEquals("A+B", parsePairingLink("paddesk://$address?id=$hostId&name=A+B")?.name)
    }

    @Test fun rejectsInvalidSchemeHostAndPort() {
        for (uri in listOf(
            "https://$address?id=$hostId",
            "paddesk://$host?id=$hostId",
            "paddesk://$host:0?id=$hostId",
            "paddesk://$host:65536?id=$hostId",
            "paddesk://$host:text?id=$hostId",
            "paddesk://192.168.1.256:47890?id=$hostId",
            "paddesk://office.local:47890?id=$hostId",
            "paddesk://[::1]:47890?id=$hostId",
        )) assertNull(uri, parsePairingLink(uri))
    }

    @Test fun rejectsMissingMalformedAndDuplicateIds() {
        for (query in listOf("name=Office", "id=$hostId$hostId", "id=0123456789abcdeg", "id=$hostId&id=$hostId")) {
            assertNull(query, parsePairingLink("paddesk://$address?$query"))
        }
    }
    @Test fun rejectsAmbiguousOrMisleadingQrLinks() {
        assertNull(parsePairingLink("paddesk://office@$address?id=$hostId"))
        assertNull(parsePairingLink("paddesk://$address/other?id=$hostId"))
        assertNull(parsePairingLink("paddesk://$address?id=$hostId#other"))
        assertNull(parsePairingLink("paddesk://$address?name=First&name=Second&id=$hostId"))
    }
}
