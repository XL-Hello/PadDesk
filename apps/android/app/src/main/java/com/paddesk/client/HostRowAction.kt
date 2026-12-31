package com.paddesk.client

internal enum class HostRowAction(val label: String) {
    Connect("连接"), Cancel("取消"), Disconnect("断开"), Switch("切换"),
}

internal fun resolveHostRowAction(
    hostId: String,
    address: String,
    active: ActiveSessionMeta?,
    connecting: LanTarget?,
): HostRowAction = when {
    connecting?.matches(hostId, address) == true -> HostRowAction.Cancel
    active == null -> HostRowAction.Connect
    !active.isUsb && active.hostIdHex.equals(hostId, ignoreCase = true) -> HostRowAction.Disconnect
    else -> HostRowAction.Switch
}
