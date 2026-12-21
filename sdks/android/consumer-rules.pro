# Keep JNI native bridge methods and symbols intact under R8 / ProGuard minification.
-keep class io.siltsearch.SiltNative {
    *;
}
