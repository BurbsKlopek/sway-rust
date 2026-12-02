plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val userHome: String = System.getProperty("user.home") ?: ""
val signingDirCandidates = listOf(
    File("$userHome/Documents/Android Signing"),
    File("$userHome/Documents/Android Development/Android Signing")
)
val activeSigningDir = signingDirCandidates.firstOrNull {
    File(it, "burbsklopek.jks").isFile && File(it, "burbsklopek.jks.pass").isFile
}
val envKeystorePath: String? = System.getenv("SWAY_KEYSTORE_PATH")?.takeIf { File(it).isFile }
val envKeystorePass: String? = System.getenv("SWAY_KEYSTORE_PASSWORD")?.takeIf { it.isNotEmpty() }
val envKeyAlias: String? = System.getenv("SWAY_KEY_ALIAS")?.takeIf { it.isNotEmpty() }
val envKeyPass: String? = System.getenv("SWAY_KEY_PASSWORD")?.takeIf { it.isNotEmpty() }
val hasEnvReleaseSigning = envKeystorePath != null && envKeystorePass != null && envKeyAlias != null && envKeyPass != null
val hasReleaseSigning = hasEnvReleaseSigning || activeSigningDir != null
val allowDebugReleaseSigning = providers.gradleProperty("allowDebugReleaseSigning").orNull == "true"

android {
    namespace = "com.burbsklopek.swayrust"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.burbsklopek.swayrust"
        minSdk = 26
        targetSdk = 35
        versionCode = 2
        versionName = "1.1.0"

        ndk {
            abiFilters += listOf("armeabi-v7a", "arm64-v8a")
        }
    }

    signingConfigs {
        if (hasEnvReleaseSigning) {
            create("burbsRelease") {
                storeFile = File(envKeystorePath!!)
                storePassword = envKeystorePass!!
                keyAlias = envKeyAlias!!
                keyPassword = envKeyPass!!
                enableV1Signing = true
                enableV2Signing = true
                enableV3Signing = true
            }
        } else if (activeSigningDir != null) {
            create("burbsRelease") {
                storeFile = File(activeSigningDir, "burbsklopek.jks")
                val pass = File(activeSigningDir, "burbsklopek.jks.pass").readText().trim()
                storePassword = pass
                keyAlias = "burbsklopek"
                keyPassword = pass
                enableV1Signing = true
                enableV2Signing = true
                enableV3Signing = true
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            signingConfig = when {
                hasReleaseSigning -> signingConfigs.getByName("burbsRelease")
                allowDebugReleaseSigning -> signingConfigs.getByName("debug")
                else -> null
            }
        }
        debug {
            isDebuggable = true
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

gradle.taskGraph.whenReady {
    val releasePackageTasks = setOf("assembleRelease", "bundleRelease", "packageRelease")
    val buildingReleasePackage = allTasks.any { it.project == project && it.name in releasePackageTasks }
    if (buildingReleasePackage && !hasReleaseSigning && !allowDebugReleaseSigning) {
        throw GradleException(
            "Release signing keystore not configured (set SWAY_KEYSTORE_* env vars or ~/Documents/Android Signing/burbsklopek.jks). Pass -PallowDebugReleaseSigning=true only for explicit local debug testing."
        )
    }
}

dependencies {
    // Pure Native Rust OpenGL ES 3.0 build: zero WebView, zero Compose/AppCompat overhead
}
