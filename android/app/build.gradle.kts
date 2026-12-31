plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "io.shadowfilesync.android"
    compileSdk = 36

    defaultConfig {
        applicationId = "io.shadowfilesync.android"
        minSdk = 26
        targetSdk = 36
        versionCode = System.getenv("SFS_VERSION_CODE")?.toIntOrNull() ?: 30
        versionName = System.getenv("SFS_VERSION_NAME")?.takeIf { it.isNotBlank() } ?: "0.3.0"

        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    signingConfigs {
        // Stable, committed debug keystore so every local & GitHub Actions APK shares the exact
        // same signature and upgrades cleanly in-place without uninstalling or losing app data.
        getByName("debug") {
            storeFile = file("debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
        val customStore = System.getenv("SFS_SIGNING_STORE_FILE")?.takeIf { it.isNotBlank() }
        if (customStore != null) {
            create("customRelease") {
                storeFile = file(customStore)
                storePassword = System.getenv("SFS_SIGNING_STORE_PASSWORD").orEmpty()
                keyAlias = System.getenv("SFS_SIGNING_KEY_ALIAS").orEmpty()
                keyPassword = System.getenv("SFS_SIGNING_KEY_PASSWORD").orEmpty()
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            signingConfig = signingConfigs.findByName("customRelease")
                ?: signingConfigs.getByName("debug")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    lint {
        checkReleaseBuilds = false
    }

    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.01.00")
    implementation(composeBom)

    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.8.7")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.compose.animation:animation")
}
