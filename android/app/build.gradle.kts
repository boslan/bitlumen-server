import java.io.File

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Release APKs are signed with the project key only, supplied by the build
// (Dockerfile.android mounts it as a BuildKit secret). Debug and unit-test
// builds need no key; any release packaging task without one fails here.
val releaseSigningEnv = listOf(
    "BITLUMEN_ANDROID_KEYSTORE",
    "BITLUMEN_ANDROID_KEYSTORE_PASSWORD",
    "BITLUMEN_ANDROID_KEY_ALIAS",
    "BITLUMEN_ANDROID_KEY_PASSWORD",
).associateWith { System.getenv(it).orEmpty() }

val releaseSigningProblem: String? = run {
    val missing = releaseSigningEnv.filterValues { it.isBlank() }.keys
    val keystore = File(releaseSigningEnv.getValue("BITLUMEN_ANDROID_KEYSTORE"))
    when {
        missing.isNotEmpty() ->
            "Release signing key missing: set ${missing.joinToString(", ")}. " +
                "Release APKs are never signed with the debug key."
        !keystore.isFile ->
            "BITLUMEN_ANDROID_KEYSTORE=${keystore.path} is not a file."
        else -> null
    }
}

gradle.taskGraph.whenReady {
    val releaseTask = Regex("^(assemble|package|bundle|sign)\\w*Release$")
    val wanted = allTasks.filter { it.project == project && releaseTask.matches(it.name) }
    if (releaseSigningProblem != null && wanted.isNotEmpty()) {
        throw GradleException("$releaseSigningProblem (task ${wanted.first().path})")
    }
}

android {
    namespace = "org.bitlumen.server"
    compileSdk = 35

    defaultConfig {
        applicationId = "org.bitlumen.server"
        minSdk = 24
        targetSdk = 34
        versionCode = 20
        versionName = "0.2.0"
    }

    signingConfigs {
        if (releaseSigningProblem == null) {
            create("release") {
                storeFile = File(releaseSigningEnv.getValue("BITLUMEN_ANDROID_KEYSTORE"))
                storePassword = releaseSigningEnv.getValue("BITLUMEN_ANDROID_KEYSTORE_PASSWORD")
                keyAlias = releaseSigningEnv.getValue("BITLUMEN_ANDROID_KEY_ALIAS")
                keyPassword = releaseSigningEnv.getValue("BITLUMEN_ANDROID_KEY_PASSWORD")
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
            // Only the project key: an APK signed by any other key cannot update
            // an installed BitLumen. Without it the release tasks fail (below).
            signingConfig = signingConfigs.findByName("release")
        }
        debug {
            isMinifyEnabled = false
        }
    }

    splits {
        abi {
            isEnable = true
            reset()
            include("arm64-v8a", "armeabi-v7a")
            isUniversalApk = true
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = true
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

androidComponents {
    onVariants { variant ->
        variant.outputs.forEach { output ->
            val abiFilter = output.filters.find {
                it.filterType == com.android.build.api.variant.FilterConfiguration.FilterType.ABI
            }?.identifier ?: "universal"
            @Suppress("UnstableApiUsage")
            if (output is com.android.build.api.variant.impl.VariantOutputImpl) {
                output.outputFileName.set("BitLumen-$abiFilter.apk")
            }
        }
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("com.google.zxing:core:3.5.3")
    testImplementation("junit:junit:4.13.2")
}
