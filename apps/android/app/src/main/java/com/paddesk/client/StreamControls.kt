package com.paddesk.client

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.absoluteOffset
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBarsIgnoringVisibility
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.AbsoluteAlignment
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import kotlin.math.roundToInt
import kotlinx.coroutines.delay

internal val streamHandleTouchSize = 48.dp
private val handleWidth = 14.dp

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun StreamControls(
    dock: FloatingHandleState,
    expanded: Boolean,
    onDock: (FloatingHandleState) -> Unit,
    onExpand: () -> Unit,
    onDismiss: () -> Unit,
    toolbar: @Composable () -> Unit,
) {
    Box(Modifier.fillMaxSize()) {
        if (expanded) {
            Box(
                Modifier.matchParentSize()
                    .clickable(remember { MutableInteractionSource() }, indication = null, onClick = onDismiss)
                    .semantics { contentDescription = "收起串流工具栏" },
            )
        }
        BoxWithConstraints(
            Modifier.fillMaxSize()
                .windowInsetsPadding(WindowInsets.displayCutout.union(WindowInsets.navigationBarsIgnoringVisibility))
                .padding(vertical = 12.dp),
        ) {
            val targetSize = with(LocalDensity.current) { streamHandleTouchSize.roundToPx().toFloat() }
            val bounds = remember(constraints.maxWidth, constraints.maxHeight, targetSize) {
                HandleBounds(0f, 0f, constraints.maxWidth.toFloat(), constraints.maxHeight.toFloat(), targetSize)
            }
            if (expanded) {
                AnchoredToolbar(bounds.position(dock), dock.edge, toolbar)
            } else {
                DockHandle(dock, bounds, onDock, onExpand)
            }
        }
    }
}

@Composable
private fun DockHandle(
    dock: FloatingHandleState,
    bounds: HandleBounds,
    onDock: (FloatingHandleState) -> Unit,
    onExpand: () -> Unit,
) {
    var dragPosition by remember(bounds, dock) { mutableStateOf<HandlePosition?>(null) }
    var pressed by remember { mutableStateOf(false) }
    var interaction by remember { mutableIntStateOf(0) }
    var idle by remember { mutableStateOf(false) }
    val saveDock by rememberUpdatedState(onDock)
    val expand by rememberUpdatedState(onExpand)
    LaunchedEffect(pressed, interaction) {
        idle = false
        if (!pressed) {
            delay(3_000)
            idle = true
        }
    }
    val idleProgress by animateFloatAsState(if (idle) 1f else 0f, tween(200), label = "handle idle")
    val left = dock.edge == HandleEdge.LEFT
    val shape = if (left) RoundedCornerShape(topEnd = 7.dp, bottomEnd = 7.dp)
    else RoundedCornerShape(topStart = 7.dp, bottomStart = 7.dp)
    Box(
        Modifier
            .absoluteOffset {
                val position = dragPosition ?: bounds.position(dock)
                IntOffset(position.x.roundToInt(), position.y.roundToInt())
            }
            .size(streamHandleTouchSize)
            .clipToBounds()
            .semantics {
                role = Role.Button
                contentDescription = "打开串流工具栏"
                onClick {
                    expand()
                    true
                }
            }
            .pointerInput(bounds, dock) {
                awaitEachGesture {
                    val down = awaitFirstDown()
                    down.consume()
                    pressed = true
                    interaction++
                    idle = false
                    val start = bounds.position(dock)
                    var distance = Offset.Zero
                    try {
                        while (true) {
                            val change = awaitPointerEvent().changes.firstOrNull { it.id == down.id } ?: break
                            if (change.isConsumed) break
                            if (!change.pressed) {
                                change.consume()
                                val moved = dragPosition
                                if (moved == null) expand() else saveDock(bounds.snap(moved, dock))
                                break
                            }
                            distance += change.positionChange()
                            if (dragPosition != null || distance.getDistance() > viewConfiguration.touchSlop) {
                                dragPosition = bounds.drag(start, distance.x, distance.y)
                                change.consume()
                            }
                        }
                    } finally {
                        dragPosition = null
                        pressed = false
                    }
                }
            },
    ) {
        Box(
            Modifier.align(if (left) AbsoluteAlignment.CenterLeft else AbsoluteAlignment.CenterRight)
                .size(handleWidth, streamHandleTouchSize)
                .graphicsLayer {
                    val progress = if (idle) idleProgress else 0f
                    alpha = 1f - 0.72f * progress
                    translationX = (if (left) -5.dp else 5.dp).toPx() * progress
                }
                .background(MintTokens.bgRaised, shape)
                .border(1.dp, MintTokens.borderSubtle, shape),
            contentAlignment = Alignment.Center,
        ) {
            Box(Modifier.size(2.dp, 20.dp).background(MintTokens.accentFill, MintTokens.badge))
        }
    }
}

@Composable
private fun AnchoredToolbar(anchor: HandlePosition, edge: HandleEdge, content: @Composable () -> Unit) {
    Layout(content = {
        Surface(
            color = MintTokens.bgRaised.copy(alpha = 0.94f),
            shape = MintTokens.floating,
            border = BorderStroke(1.dp, MintTokens.borderSubtle),
            shadowElevation = 4.dp,
            content = content,
        )
    }) { measurables, constraints ->
        val width = constraints.maxWidth
        val height = constraints.maxHeight
        val margin = minOf(12.dp.roundToPx(), width / 2)
        val panel = measurables.single().measure(
            Constraints(maxWidth = minOf(360.dp.roundToPx(), width - 2 * margin), maxHeight = height),
        )
        val gap = (handleWidth + 8.dp).roundToPx()
        val anchorX = anchor.x.roundToInt()
        val x = when (edge) {
            HandleEdge.LEFT -> anchorX + gap
            HandleEdge.RIGHT -> anchorX + streamHandleTouchSize.roundToPx() - gap - panel.width
        }.coerceIn(margin, width - margin - panel.width)
        val y = (anchor.y.roundToInt() + (streamHandleTouchSize.roundToPx() - panel.height) / 2)
            .coerceIn(0, height - panel.height)
        layout(width, height) { panel.place(x, y) }
    }
}
