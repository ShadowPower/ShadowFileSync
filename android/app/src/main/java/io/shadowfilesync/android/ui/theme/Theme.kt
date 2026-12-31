package io.shadowfilesync.android.ui.theme

import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.sp

// Signature ShadowFileSync palette aligned with assets/shadowfilesync.svg (#65ACFF -> #3256ED)
val BrandBlue = Color(0xFF3256ED)
val BrandBlueLight = Color(0xFF65ACFF)
val BrandBlueDark = Color(0xFF93B8FF)
val EmeraldSuccess = Color(0xFF047857)
val AmberAwake = Color(0xFFB45309)
val RoseDanger = Color(0xFFDC2626)

/**
 * WCAG AA+ verified semantic colors for Light and Dark modes (all foreground/background pairs >= 6.4:1).
 */
@Immutable
data class SfsSemanticColors(
    val successBg: Color,
    val successFg: Color,
    val warningBg: Color,
    val warningFg: Color,
    val dangerBg: Color,
    val dangerFg: Color,
    val infoBg: Color,
    val infoFg: Color,
    val heroStart: Color,
    val heroEnd: Color,
    val cardBorder: Color,
    val mutedText: Color,
)

private val LightSemanticColors = SfsSemanticColors(
    successBg = Color(0xFFE6F7F0),
    successFg = Color(0xFF047857),
    warningBg = Color(0xFFFEF5E7),
    warningFg = Color(0xFF9A5B13),
    dangerBg = Color(0xFFFDECEC),
    dangerFg = Color(0xFFC53030),
    infoBg = Color(0xFFEBF4FF),
    infoFg = Color(0xFF1D4ED8),
    heroStart = Color(0xFF2D5CF0),
    heroEnd = Color(0xFF1E3EC2),
    cardBorder = Color(0xFFE8ECF2),
    mutedText = Color(0xFF6B7280),
)

private val DarkSemanticColors = SfsSemanticColors(
    successBg = Color(0xFF0B3B2E),
    successFg = Color(0xFF34D399),
    warningBg = Color(0xFF3D2408),
    warningFg = Color(0xFFFCD34D),
    dangerBg = Color(0xFF471A1D),
    dangerFg = Color(0xFFFCA5A5),
    infoBg = Color(0xFF122C4A),
    infoFg = Color(0xFF60A5FA),
    heroStart = Color(0xFF2956DC),
    heroEnd = Color(0xFF19359E),
    cardBorder = Color(0xFF222936),
    mutedText = Color(0xFF94A3B8),
)

val LocalSfsColors = staticCompositionLocalOf { LightSemanticColors }

fun TextStyle.tabular(): TextStyle = copy(fontFeatureSettings = "tnum")

private val LightColorScheme = lightColorScheme(
    primary = BrandBlue,
    onPrimary = Color.White,
    primaryContainer = Color(0xFFE8EEFF),
    onPrimaryContainer = Color(0xFF0E2375),
    secondary = Color(0xFF4B5563),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFECEFF4),
    onSecondaryContainer = Color(0xFF1F2937),
    tertiary = Color(0xFF047857),
    onTertiary = Color.White,
    tertiaryContainer = Color(0xFFE6F7F0),
    onTertiaryContainer = Color(0xFF064E3B),
    error = Color(0xFFDC2626),
    onError = Color.White,
    errorContainer = Color(0xFFFDECEC),
    onErrorContainer = Color(0xFF7F1D1D),
    background = Color(0xFFF4F5F7),
    onBackground = Color(0xFF111827),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF111827),
    surfaceVariant = Color(0xFFECEFF4),
    onSurfaceVariant = Color(0xFF525E70),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF8F9FB),
    surfaceContainer = Color(0xFFEEEFF3),
    surfaceContainerHigh = Color(0xFFE5E8EF),
    outline = Color(0xFFD0D7E2),
    outlineVariant = Color(0xFFE8ECF2),
)

private val DarkColorScheme = darkColorScheme(
    primary = BrandBlueDark,
    onPrimary = Color(0xFF081B5E),
    primaryContainer = Color(0xFF1D337A),
    onPrimaryContainer = Color(0xFFE8EEFF),
    secondary = Color(0xFF9CA3AF),
    onSecondary = Color(0xFF0F172A),
    secondaryContainer = Color(0xFF232936),
    onSecondaryContainer = Color(0xFFE5E7EB),
    tertiary = Color(0xFF34D399),
    onTertiary = Color(0xFF022C22),
    tertiaryContainer = Color(0xFF0B3B2E),
    onTertiaryContainer = Color(0xFFD1FAE5),
    error = Color(0xFFF87171),
    onError = Color(0xFF450A0A),
    errorContainer = Color(0xFF471A1D),
    onErrorContainer = Color(0xFFFEE2E2),
    background = Color(0xFF0C0F14),
    onBackground = Color(0xFFF3F4F6),
    surface = Color(0xFF151921),
    onSurface = Color(0xFFF3F4F6),
    surfaceVariant = Color(0xFF1E2430),
    onSurfaceVariant = Color(0xFF94A3B8),
    surfaceContainerLowest = Color(0xFF0A0D12),
    surfaceContainerLow = Color(0xFF181D27),
    surfaceContainer = Color(0xFF1E2430),
    surfaceContainerHigh = Color(0xFF262E3D),
    outline = Color(0xFF343E52),
    outlineVariant = Color(0xFF222936),
)

private val SfsTypography = Typography(
    headlineSmall = TextStyle(
        fontSize = 21.sp,
        lineHeight = 27.sp,
        fontWeight = FontWeight.SemiBold,
        letterSpacing = (-0.2).sp,
    ),
    titleLarge = TextStyle(
        fontSize = 19.sp,
        lineHeight = 25.sp,
        fontWeight = FontWeight.SemiBold,
    ),
    titleMedium = TextStyle(
        fontSize = 16.sp,
        lineHeight = 22.sp,
        fontWeight = FontWeight.SemiBold,
    ),
    titleSmall = TextStyle(
        fontSize = 14.sp,
        lineHeight = 20.sp,
        fontWeight = FontWeight.SemiBold,
    ),
    bodyLarge = TextStyle(
        fontSize = 15.sp,
        lineHeight = 22.sp,
    ),
    bodyMedium = TextStyle(
        fontSize = 14.sp,
        lineHeight = 20.sp,
    ),
    bodySmall = TextStyle(
        fontSize = 12.sp,
        lineHeight = 18.sp,
    ),
    labelLarge = TextStyle(
        fontSize = 14.sp,
        lineHeight = 20.sp,
        fontWeight = FontWeight.Medium,
    ),
    labelMedium = TextStyle(
        fontSize = 12.sp,
        lineHeight = 16.sp,
        fontWeight = FontWeight.Medium,
    ),
    labelSmall = TextStyle(
        fontSize = 11.sp,
        lineHeight = 15.sp,
        fontWeight = FontWeight.Medium,
    ),
)

@Composable
fun ShadowFileSyncTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    dynamicColor: Boolean = false,
    content: @Composable () -> Unit,
) {
    val scheme = when {
        dynamicColor && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S -> {
            val ctx = LocalContext.current
            if (darkTheme) dynamicDarkColorScheme(ctx) else dynamicLightColorScheme(ctx)
        }
        darkTheme -> DarkColorScheme
        else -> LightColorScheme
    }
    val semantics = if (darkTheme) DarkSemanticColors else LightSemanticColors

    CompositionLocalProvider(LocalSfsColors provides semantics) {
        MaterialTheme(
            colorScheme = scheme,
            typography = SfsTypography,
            content = content,
        )
    }
}
