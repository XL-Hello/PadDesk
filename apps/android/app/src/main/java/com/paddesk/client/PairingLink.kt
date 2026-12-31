package com.paddesk.client

import java.net.URI
import java.net.URLDecoder

internal data class LanTarget(val address: String, val hostId: String?, val name: String? = null) {
    fun matches(hostId: String, address: String): Boolean = this.hostId?.equals(hostId, ignoreCase = true)
        ?: (this.address == address || "${this.address}:47890" == address)
}

private val hostIdPattern = Regex("[0-9a-fA-F]{16}")
private val ipv4Octet = Regex("0|[1-9][0-9]{0,2}")

internal fun parsePairingLink(text: String): LanTarget? = runCatching {
    val uri = URI(text.trim())
    val host = requireNotNull(uri.host)
    val octets = host.split('.')
    require(octets.size == 4 && octets.all { it.matches(ipv4Octet) && it.toInt() <= 255 })
    require(uri.scheme.equals("paddesk", ignoreCase = true) && uri.port in 1..65535)
    require(uri.userInfo == null && uri.fragment == null && uri.path.isNullOrEmpty())

    // Host uses encodeURIComponent. Preserve a literal '+' in query values.
    fun decode(value: String) = URLDecoder.decode(value.replace("+", "%2B"), Charsets.UTF_8.name())
    val query = requireNotNull(uri.rawQuery).split('&').map { field ->
        decode(field.substringBefore('=')) to decode(field.substringAfter('=', ""))
    }.groupBy({ it.first }, { it.second })
    val hostId = requireNotNull(query["id"]).single()
    require(hostId.matches(hostIdPattern))
    LanTarget("$host:${uri.port}", hostId.lowercase(), query["name"]?.single())
}.getOrNull()
