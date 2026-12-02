# Keep kotlinx.serialization & WebView JS bridge
-keepattributes *Annotation*, Signature, InnerClasses
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}

# Keep WorkManager worker instantiated via reflection
-keep class app.lss.offline.data.sync.SyncWorker {
    public <init>(android.content.Context, androidx.work.WorkerParameters);
}

# Keep Room database generated implementation
-keep class * extends androidx.room.RoomDatabase
-keep @androidx.room.Entity class *
-keep class app.lss.offline.data.db.** { *; }

# Suppress optional SSL provider warnings from OkHttp
-dontwarn org.conscrypt.**
-dontwarn org.bouncycastle.**
-dontwarn org.openjsse.**
