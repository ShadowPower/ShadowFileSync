# Keep JNI entrypoints and Rust -> Kotlin static callback (`onNativeMediaScan`)
-keep class io.shadowfilesync.android.nativebridge.SfsNative { *; }
-keepclasseswithmembernames class * {
    native <methods>;
}
