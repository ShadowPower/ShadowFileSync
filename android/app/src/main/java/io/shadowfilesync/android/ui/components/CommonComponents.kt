package io.shadowfilesync.android.ui.components

import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Laptop
import androidx.compose.material.icons.rounded.Smartphone
import androidx.compose.material.icons.rounded.TabletAndroid
import androidx.compose.material.icons.rounded.WbSunny
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.painter.Painter
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.shadowfilesync.android.ui.theme.LocalSfsColors
import io.shadowfilesync.android.ui.theme.tabular
import java.util.Locale

object FormatUtils {
    // Fast zero-Formatter byte formatting (avoids java.util.Formatter regex parsing during 120fps scroll!)
    fun formatBytes(bytes: Long): String {
        val b = bytes.coerceAtLeast(0L)
        return when {
            b >= 1073741824L -> {
                val hundredths = (b * 100L + 536870912L) / 1073741824L
                val whole = hundredths / 100L
                val frac = hundredths % 100L
                if (frac < 10L) "$whole.0$frac GB" else "$whole.$frac GB"
            }
            b >= 1048576L -> {
                val tenths = (b * 10L + 524288L) / 1048576L
                "${tenths / 10L}.${tenths % 10L} MB"
            }
            b >= 1024L -> {
                val tenths = (b * 10L + 512L) / 1024L
                "${tenths / 10L}.${tenths % 10L} KB"
            }
            else -> "$b B"
        }
    }

    fun formatSpeed(bps: Long): String = "${formatBytes(bps)}/s"

    fun formatFilesPerSec(fps: Double): String = when {
        fps >= 100.0 -> "${fps.toInt()} 文件/秒"
        fps >= 0.05 -> String.format(Locale.US, "%.1f 文件/秒", fps)
        else -> ""
    }

    fun formatElapsed(ms: Long): String = when {
        ms < 1000L -> "<1 秒"
        ms < 60_000L -> String.format(Locale.US, "%.1f 秒", ms / 1000.0)
        else -> "${ms / 60_000} 分 ${(ms % 60_000) / 1000} 秒"
    }

    fun formatRtt(ms: Double): String =
        if (ms < 1.0) "<1 ms" else String.format(Locale.US, "%.1f ms", ms)

    fun formatEta(bytesRemaining: Long, speedBps: Long): String? {
        if (bytesRemaining <= 0L || speedBps <= 0L) return null
        val secs = (bytesRemaining / speedBps).coerceAtLeast(1L)
        return when {
            secs >= 3600L -> "${secs / 3600}小时${(secs % 3600) / 60}分"
            secs >= 60L -> "${secs / 60}分${secs % 60}秒"
            else -> "约 ${secs}秒"
        }
    }

    /**
     * Human-friendly middle-ellipsized path that preserves the active leaf folders
     * so `/storage/emulated/0/Download/ShadowFileSync` renders as `内部存储/Download/ShadowFileSync`
     * instead of clipping at `/storage/emulated/0/Do…`.
     */
    fun formatDisplayPath(raw: String): String {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) return ""
        val friendly = when {
            trimmed == "/storage/emulated/0" -> "内部存储"
            trimmed.startsWith("/storage/emulated/0/") ->
                "内部存储/" + trimmed.removePrefix("/storage/emulated/0/")
            else -> trimmed
        }
        val parts = friendly.split('/').filter { it.isNotEmpty() }
        if (parts.size <= 3 || friendly.length <= 34) return friendly
        val lead = if (friendly.startsWith("/")) "/${parts.first()}" else parts.first()
        return "$lead/…/${parts[parts.size - 2]}/${parts.last()}"
    }
}

fun deviceIconFor(os: String, form: String): ImageVector = when {
    form.equals("tablet", ignoreCase = true) -> Icons.Rounded.TabletAndroid
    form.equals("phone", ignoreCase = true) ||
        os.equals("Android", ignoreCase = true) ||
        os.equals("iOS", ignoreCase = true) -> Icons.Rounded.Smartphone
    os.equals("macOS", ignoreCase = true) -> Icons.Rounded.Laptop
    else -> Icons.Rounded.Computer
}

/**
 * Standardized surface card with crisp 1dp subtle border so cards stand out clearly
 * in both Light and Dark themes without inconsistent elevation drift.
 */
@Composable
fun SfsCard(
    modifier: Modifier = Modifier,
    containerColor: Color = MaterialTheme.colorScheme.surface,
    borderColor: Color = LocalSfsColors.current.cardBorder,
    contentPadding: PaddingValues = PaddingValues(16.dp),
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(18.dp),
        color = containerColor,
        border = BorderStroke(0.75.dp, borderColor),
    ) {
        Column(
            modifier = Modifier.padding(contentPadding),
            content = content,
        )
    }
}

/**
 * Refined tactile pill switcher inside a muted rounded track (replaces boxy outlined M3
 * SegmentedButtons with a calm, modern, non-jumping surface pill).
 */
@Composable
fun SfsSegmentedPill(
    options: List<String>,
    selectedIndex: Int,
    onSelect: (Int) -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(14.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(4.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            options.forEachIndexed { idx, label ->
                val selected = idx == selectedIndex
                Surface(
                    shape = RoundedCornerShape(10.dp),
                    color = if (selected) MaterialTheme.colorScheme.surface else Color.Transparent,
                    shadowElevation = if (selected) 1.5.dp else 0.dp,
                    modifier = Modifier
                        .weight(1f)
                        .clip(RoundedCornerShape(10.dp))
                        .clickable { if (!selected) onSelect(idx) },
                ) {
                    Box(
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 9.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = label,
                            style = MaterialTheme.typography.labelLarge,
                            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                            color = if (selected) MaterialTheme.colorScheme.onSurface
                            else MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            softWrap = false,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }
        }
    }
}

@Composable
fun DeviceAvatar(
    os: String,
    form: String,
    tint: Color = MaterialTheme.colorScheme.primary,
    containerColor: Color = MaterialTheme.colorScheme.primaryContainer,
    size: Dp = 44.dp,
) {
    Box(
        modifier = Modifier
            .size(size)
            .clip(RoundedCornerShape(14.dp))
            .background(containerColor),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = deviceIconFor(os, form),
            contentDescription = os,
            tint = tint,
            modifier = Modifier.size(size * 0.54f),
        )
    }
}

@Composable
fun KeepScreenOnBadge(
    modifier: Modifier = Modifier,
    text: String = "屏幕常亮中",
    onDarkHero: Boolean = false,
) {
    val colors = LocalSfsColors.current
    val bg = if (onDarkHero) Color.White.copy(alpha = 0.22f) else colors.warningBg
    val fg = if (onDarkHero) Color.White else colors.warningFg

    val transition = rememberInfiniteTransition(label = "awake_pulse")
    val iconAlpha by transition.animateFloat(
        initialValue = 0.65f,
        targetValue = 1.0f,
        animationSpec = infiniteRepeatable(
            animation = tween(1200),
            repeatMode = RepeatMode.Reverse,
        ),
        label = "awake_alpha",
    )
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(999.dp),
        color = bg,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Icon(
                imageVector = Icons.Rounded.WbSunny,
                contentDescription = null,
                tint = fg.copy(alpha = iconAlpha),
                modifier = Modifier.size(14.dp),
            )
            Text(
                text = text,
                style = MaterialTheme.typography.labelSmall,
                color = fg,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                softWrap = false,
            )
        }
    }
}

@Composable
fun StatusPill(
    text: String,
    containerColor: Color,
    contentColor: Color,
    modifier: Modifier = Modifier,
    icon: ImageVector? = null,
) {
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(999.dp),
        color = containerColor,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 9.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            if (icon != null) {
                Icon(
                    imageVector = icon,
                    contentDescription = null,
                    tint = contentColor,
                    modifier = Modifier.size(13.dp),
                )
            }
            Text(
                text = text,
                style = MaterialTheme.typography.labelSmall.tabular().copy(
                    platformStyle = PlatformTextStyle(includeFontPadding = false),
                ),
                color = contentColor,
                maxLines = 1,
                softWrap = false,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
fun DirectionStatusPill(
    fromText: String,
    toText: String,
    arrowPainter: Painter,
    containerColor: Color,
    contentColor: Color,
    modifier: Modifier = Modifier,
) {
    val pillTextStyle = MaterialTheme.typography.labelSmall.tabular().copy(
        platformStyle = PlatformTextStyle(includeFontPadding = false),
    )
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(999.dp),
        color = containerColor,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 9.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = fromText,
                style = pillTextStyle,
                color = contentColor,
                maxLines = 1,
                softWrap = false,
            )
            Icon(
                painter = arrowPainter,
                contentDescription = null,
                tint = contentColor,
                modifier = Modifier.size(11.dp),
            )
            Text(
                text = toText,
                style = pillTextStyle,
                color = contentColor,
                maxLines = 1,
                softWrap = false,
            )
        }
    }
}

@Composable
fun SectionHeader(
    title: String,
    trailing: (@Composable () -> Unit)? = null,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 4.dp, vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = title,
            style = MaterialTheme.typography.titleSmall.tabular(),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f, fill = false),
        )
        if (trailing != null) {
            Spacer(Modifier.width(8.dp))
            trailing()
        }
    }
}

// 8-color SAS visual verification palette matching Desktop ShadowFileSync (`SAS_PALETTE`)
private val SasPalette = listOf(
    Color(0xFF2563EB), // Blue
    Color(0xFF059669), // Emerald
    Color(0xFFD97706), // Amber
    Color(0xFFDC2626), // Red
    Color(0xFF7C3AED), // Violet
    Color(0xFF0891B2), // Cyan
    Color(0xFFDB2777), // Pink
    Color(0xFF4F46E5), // Indigo
)

@Composable
fun SasCodeVisual(
    digits: String,
    colors: List<Int>,
    modifier: Modifier = Modifier,
) {
    val fontScale = LocalDensity.current.fontScale.coerceAtLeast(1f)
    val digitSize = (30f / fontScale).coerceIn(20f, 30f).sp
    val digitSpacing = if (fontScale > 1.3f) 2.5.sp else 4.sp
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(18.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
        border = BorderStroke(1.dp, LocalSfsColors.current.cardBorder),
    ) {
        Column(
            modifier = Modifier.padding(vertical = 16.dp, horizontal = 16.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = digits,
                fontFamily = FontFamily.Monospace,
                fontSize = digitSize,
                fontWeight = FontWeight.Bold,
                letterSpacing = digitSpacing,
                maxLines = 1,
                softWrap = false,
                color = MaterialTheme.colorScheme.onSurface,
            )
            if (colors.isNotEmpty()) {
                Row(
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    colors.forEach { idx ->
                        val c = SasPalette[idx.coerceIn(0, SasPalette.lastIndex)]
                        Box(
                            modifier = Modifier
                                .width(26.dp)
                                .height(10.dp)
                                .clip(RoundedCornerShape(4.dp))
                                .background(c)
                                .border(
                                    width = 1.dp,
                                    color = MaterialTheme.colorScheme.surface.copy(alpha = 0.85f),
                                    shape = RoundedCornerShape(4.dp),
                                ),
                        )
                    }
                }
            }
        }
    }
}

@Composable
fun StoragePermissionBanner(
    onRequestPermission: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val colors = LocalSfsColors.current
    SfsCard(
        modifier = modifier,
        containerColor = colors.dangerBg.copy(alpha = 0.72f),
        borderColor = colors.dangerFg.copy(alpha = 0.25f),
        contentPadding = PaddingValues(16.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(40.dp)
                        .clip(RoundedCornerShape(12.dp))
                        .background(colors.dangerFg.copy(alpha = 0.14f)),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.FolderOpen,
                        contentDescription = null,
                        tint = colors.dangerFg,
                    )
                }
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = "需要「所有文件访问」权限",
                        style = MaterialTheme.typography.titleSmall,
                        color = colors.dangerFg,
                    )
                    Text(
                        text = "需要文件访问权限以同步本机文件",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onErrorContainer,
                    )
                }
            }
            Button(
                onClick = onRequestPermission,
                colors = ButtonDefaults.buttonColors(
                    containerColor = MaterialTheme.colorScheme.error,
                    contentColor = MaterialTheme.colorScheme.onError,
                ),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("前往开启存储权限")
            }
        }
    }
}
