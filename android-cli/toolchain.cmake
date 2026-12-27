set(ANDROID_ABI "arm64-v8a")
set(ANDROID_PLATFORM "android-24")
set(ANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES ON)
include("$ENV{ANDROID_NDK_ROOT}/build/cmake/android.toolchain.cmake")
