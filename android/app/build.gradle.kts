plugins {
    id("com.android.application")
    // The Flutter Gradle Plugin must be applied after the Android and Kotlin Gradle plugins.
    id("dev.flutter.flutter-gradle-plugin")
}

android {
    namespace = "com.sentinel.control"
    compileSdk = flutter.compileSdkVersion
    ndkVersion = flutter.ndkVersion

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    defaultConfig {
        applicationId = "com.sentinel.control"
        minSdk = flutter.minSdkVersion
        targetSdk = flutter.targetSdkVersion
        versionCode = flutter.versionCode
        versionName = flutter.versionName

        ndk {
            abiFilters += listOf("armeabi-v7a", "arm64-v8a", "x86", "x86_64")
        }
    }

    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs")
        }
    }

    packaging {
        jniLibs {
            pickFirsts += listOf(
                "**/libc++_shared.so"
            )
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.getByName("debug")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }
}

tasks.register("ensureNdkLibraries") {
    doLast {
        val sdkDir = project.extensions.getByType(com.android.build.gradle.BaseExtension::class.java).sdkDirectory
        val ndkParent = File(sdkDir, "ndk")
        val ndkDir = if (ndkParent.exists()) {
            ndkParent.listFiles()?.filter { it.isDirectory }?.maxByOrNull { it.name }
        } else null

        if (ndkDir != null && ndkDir.exists()) {
            val abiMap = mapOf(
                "arm64-v8a" to "aarch64-linux-android",
                "armeabi-v7a" to "arm-linux-androideabi",
                "x86" to "i686-linux-android",
                "x86_64" to "x86_64-linux-android"
            )
            val prebuiltLlvm = File(ndkDir, "toolchains/llvm/prebuilt")
            val hostDir = prebuiltLlvm.listFiles()?.firstOrNull { it.isDirectory }
            if (hostDir != null) {
                val sysrootLib = File(hostDir, "sysroot/usr/lib")
                val jniLibsDir = file("src/main/jniLibs")
                abiMap.forEach { (abi, triple) ->
                    val srcFile = File(sysrootLib, "$triple/libc++_shared.so")
                    val dstFile = File(jniLibsDir, "$abi/libc++_shared.so")
                    if (srcFile.exists()) {
                        if (!dstFile.exists() || dstFile.length() != srcFile.length()) {
                            dstFile.parentFile.mkdirs()
                            srcFile.copyTo(dstFile, overwrite = true)
                            println("[ensureNdkLibraries] Copied $abi/libc++_shared.so (${srcFile.length()} bytes)")
                        }
                    }
                }
            }
        }

        // Clean out any manual librust_lib_control.so in src/main/jniLibs so cargokit's freshly compiled library is always used
        val jniLibsDir = file("src/main/jniLibs")
        listOf("arm64-v8a", "armeabi-v7a", "x86", "x86_64").forEach { abi ->
            val manualLib = File(jniLibsDir, "$abi/librust_lib_control.so")
            if (manualLib.exists()) {
                manualLib.delete()
            }
        }
    }
}

tasks.named("preBuild") {
    dependsOn("ensureNdkLibraries")
}

kotlin {
    compilerOptions {
        jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17
    }
}

flutter {
    source = "../.."
}
