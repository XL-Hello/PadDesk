package com.paddesk.client

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsFocusedAsState
import androidx.compose.foundation.interaction.collectIsHoveredAsState
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Shapes
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.layout.SubcomposeLayout
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties

internal object MintTokens {
    val bgCanvas = Color(0xFF071F20)
    val bgSurface = Color(0xFF102C2D)
    val bgRaised = Color(0xFF183C3D)
    val borderSubtle = Color(0xFF235653)
    val borderControl = Color(0xFF578987)
    val textPrimary = Color(0xFFF0FFFC)
    val textSecondary = Color(0xFFA4BFBC)
    val accentFill = Color(0xFF55EFD0)
    val accentHover = Color(0xFF75F5DC)
    val accentPressed = Color(0xFF38D7BA)
    val accentSoft = Color(0xFFBCFFF1)
    val accentInk = Color(0xFF062526)
    val stateSuccess = Color(0xFF70E3A6)
    val stateWarning = Color(0xFFFFD180)
    val stateError = Color(0xFFFF9292)
    val badge = RoundedCornerShape(4.dp)
    val control = RoundedCornerShape(8.dp)
    val panel = RoundedCornerShape(12.dp)
    val floating = RoundedCornerShape(16.dp)

    private fun text(size: Int, line: Int, weight: FontWeight) = TextStyle(
        fontFamily = FontFamily.SansSerif, fontSize = size.sp, lineHeight = line.sp, fontWeight = weight,
    )

    val pageTitle = text(24, 32, FontWeight.SemiBold)
    val sectionTitle = text(18, 26, FontWeight.SemiBold)
    val body = text(16, 24, FontWeight.Normal)
    val label = text(14, 20, FontWeight.Medium)
    val caption = text(13, 20, FontWeight.Normal)
}

private val mintColors = darkColorScheme(
    primary = MintTokens.accentFill,
    onPrimary = MintTokens.accentInk,
    primaryContainer = MintTokens.bgRaised,
    onPrimaryContainer = MintTokens.accentSoft,
    secondary = MintTokens.accentSoft,
    onSecondary = MintTokens.accentInk,
    secondaryContainer = MintTokens.bgRaised,
    onSecondaryContainer = MintTokens.textPrimary,
    background = MintTokens.bgCanvas,
    onBackground = MintTokens.textPrimary,
    surface = MintTokens.bgSurface,
    onSurface = MintTokens.textPrimary,
    surfaceVariant = MintTokens.bgRaised,
    onSurfaceVariant = MintTokens.textSecondary,
    surfaceContainer = MintTokens.bgSurface,
    surfaceContainerHigh = MintTokens.bgRaised,
    outline = MintTokens.borderControl,
    outlineVariant = MintTokens.borderSubtle,
    error = MintTokens.stateError,
    onError = MintTokens.accentInk,
    errorContainer = MintTokens.bgRaised,
    onErrorContainer = MintTokens.stateError,
)

@Composable
internal fun PadDeskTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = mintColors,
        typography = Typography(
            headlineSmall = MintTokens.pageTitle,
            titleLarge = MintTokens.sectionTitle,
            titleMedium = MintTokens.sectionTitle,
            bodyLarge = MintTokens.body,
            bodyMedium = MintTokens.body,
            bodySmall = MintTokens.caption,
            labelLarge = MintTokens.label,
            labelMedium = MintTokens.label,
            labelSmall = MintTokens.caption,
        ),
        shapes = Shapes(
            extraSmall = MintTokens.badge, small = MintTokens.control, medium = MintTokens.panel,
            large = MintTokens.floating, extraLarge = MintTokens.floating,
        ),
        content = content,
    )
}

internal fun Modifier.mintFocusRing(focused: Boolean) = drawBehind {
    if (focused) {
        val offset = 3.dp.toPx()
        drawRoundRect(
            color = MintTokens.accentSoft,
            topLeft = Offset(-offset, -offset),
            size = Size(size.width + 2 * offset, size.height + 2 * offset),
            cornerRadius = CornerRadius(11.dp.toPx()),
            style = Stroke(2.dp.toPx()),
        )
    }
}

@Composable
internal fun MintButton(
    label: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    primary: Boolean = false,
    quiet: Boolean = false,
    selected: Boolean = false,
    busyLabel: String? = null,
    danger: Boolean = false,
    compact: Boolean = false,
) {
    val interaction = remember { MutableInteractionSource() }
    val pressed by interaction.collectIsPressedAsState()
    val hovered by interaction.collectIsHoveredAsState()
    val focused by interaction.collectIsFocusedAsState()
    val usable = enabled && busyLabel == null
    val foreground = when {
        primary -> MintTokens.accentInk
        danger -> MintTokens.stateError
        selected -> MintTokens.accentSoft
        else -> MintTokens.textPrimary
    }
    val fill by animateColorAsState(
        targetValue = when {
            primary && usable && pressed -> MintTokens.accentPressed
            primary && usable && hovered -> MintTokens.accentHover
            primary -> MintTokens.accentFill
            usable && pressed -> Color.White.copy(alpha = .10f)
            usable && hovered -> Color.White.copy(alpha = .06f)
            selected -> MintTokens.accentFill.copy(alpha = .12f)
            else -> Color.Transparent
        },
        animationSpec = tween(120),
    )
    Button(
        onClick = onClick,
        modifier = modifier.then(if (compact) Modifier.widthIn(min = 48.dp) else Modifier)
            .heightIn(min = 48.dp).mintFocusRing(focused && usable)
            .semantics { busyLabel?.let { stateDescription = it } },
        enabled = usable,
        shape = MintTokens.control,
        interactionSource = interaction,
        contentPadding = PaddingValues(horizontal = if (compact) 8.dp else 16.dp, vertical = 8.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = fill, contentColor = foreground,
            disabledContainerColor = if (primary && busyLabel == null) fill.copy(alpha = .45f) else fill,
            disabledContentColor = if (busyLabel == null) foreground.copy(alpha = .45f) else foreground,
        ),
        border = if (primary || quiet) null else BorderStroke(
            1.dp, MintTokens.borderControl.copy(alpha = if (enabled) 1f else .45f),
        ),
    ) {
        val color = LocalContentColor.current
        SubcomposeLayout { constraints ->
            val size = subcompose("label") {
                Text(
                    label, color = color, style = MintTokens.label,
                    maxLines = if (compact) 1 else Int.MAX_VALUE,
                    overflow = if (compact) TextOverflow.Ellipsis else TextOverflow.Clip,
                )
            }
                .single().measure(constraints)
            val content = if (busyLabel == null) size else subcompose("progress") {
                CircularProgressIndicator(Modifier.size(20.dp), color = color, strokeWidth = 2.dp)
            }.single().measure(constraints)
            layout(maxOf(size.width, content.width), maxOf(size.height, content.height)) {
                content.placeRelative((maxOf(size.width, content.width) - content.width) / 2, 0)
            }
        }
    }
}

@Composable
internal fun MintField(
    label: String,
    value: String,
    onChange: (String) -> Unit,
    placeholder: String,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    error: String? = null,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
) {
    val interaction = remember { MutableInteractionSource() }
    val focused by interaction.collectIsFocusedAsState()
    Column(modifier, verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(label, style = MintTokens.label, color = MintTokens.textSecondary)
        OutlinedTextField(
            value, onChange,
            modifier = Modifier.fillMaxWidth().heightIn(min = 56.dp).mintFocusRing(focused),
            interactionSource = interaction,
            placeholder = { Text(placeholder, style = MintTokens.body) },
            enabled = enabled,
            isError = error != null,
            singleLine = true,
            keyboardOptions = keyboardOptions,
            shape = MintTokens.control,
            textStyle = MintTokens.body,
            colors = OutlinedTextFieldDefaults.colors(
                focusedContainerColor = MintTokens.bgSurface, unfocusedContainerColor = MintTokens.bgSurface,
                disabledContainerColor = MintTokens.bgSurface, errorContainerColor = MintTokens.bgSurface,
                focusedBorderColor = MintTokens.borderControl, unfocusedBorderColor = MintTokens.borderControl,
                disabledBorderColor = MintTokens.borderControl.copy(alpha = .45f),
                disabledTextColor = MintTokens.textPrimary.copy(alpha = .45f),
            ),
        )
        if (error != null) Text("! $error", color = MintTokens.stateError, style = MintTokens.caption)
    }
}

@Composable
internal fun MintBadge(message: String, color: Color) {
    Surface(shape = CircleShape, color = color.copy(alpha = .12f), contentColor = color) {
        Text(message, Modifier.padding(horizontal = 12.dp, vertical = 4.dp), style = MintTokens.label)
    }
}

@Composable
internal fun MintPanel(content: @Composable ColumnScope.() -> Unit) {
    Surface(
        Modifier.fillMaxWidth(), shape = MintTokens.panel, color = MintTokens.bgSurface,
        border = BorderStroke(1.dp, MintTokens.borderSubtle),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp), content = content)
    }
}

@Composable
internal fun MintDialog(title: String, onDismiss: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = true),
    ) {
        Box(Modifier.fillMaxWidth().padding(16.dp), contentAlignment = Alignment.Center) {
            Surface(
                Modifier.widthIn(max = 560.dp).fillMaxWidth(),
                shape = MintTokens.floating, color = MintTokens.bgRaised,
            ) {
                Column(
                    Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    Text(title, style = MintTokens.sectionTitle)
                    content()
                }
            }
        }
    }
}

@Composable
internal fun MintEmblem(modifier: Modifier = Modifier) {
    androidx.compose.foundation.Image(
        androidx.compose.ui.res.painterResource(R.drawable.paddesk_emblem), null, modifier.size(48.dp),
    )
}
