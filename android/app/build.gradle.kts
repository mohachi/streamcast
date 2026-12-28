plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.streamcast"
    compileSdk = 35

    defaultConfig {
        applicationId = "app.streamcast"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"

        // The Rust core (.so) is built separately with cargo-ndk
        // into src/main/jniLibs (see ../README.md).
        ndk {
            // arm64-v8a + armeabi-v7a: some low-RAM devices ship
            // 32-bit-only Android builds (e.g. Redmi 9A reports
            // abilist armeabi-v7a,armeabi and rejects arm64-only
            // APKs with INSTALL_FAILED_NO_MATCHING_ABIS).
            abiFilters += listOf("arm64-v8a", "armeabi-v7a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }

    packaging {
        jniLibs {
            // Legacy packaging: the .so is stored compressed and
            // extracted by the installer. With false, Android <15
            // memory-maps the library straight from the APK and
            // rejects it unless page-aligned, which fails on
            // Android 11 with INSTALL_FAILED_NO_MATCHING_ABIS
            // ("Failed to extract native libraries, res=-113").
            useLegacyPackaging = true
        }
    }
}

// License texts have a single source of truth at the repo root
// (LICENSE + generated THIRD_PARTY_LICENSES). Copy them into
// generated assets at build time (original filenames kept); the
// About screen reads them via assets.open("LICENSE" /
// "THIRD_PARTY_LICENSES").
val copyLicenseNotices by tasks.registering(Copy::class) {
    from(
        projectDir.resolve("../../LICENSE"),
        projectDir.resolve("../../THIRD_PARTY_LICENSES"),
    )
    into(layout.buildDirectory.dir("generated/licenseAssets"))
}
android.sourceSets.getByName("main").assets.srcDir(
    layout.buildDirectory.dir("generated/licenseAssets").get().asFile
)
tasks.matching { it.name.startsWith("merge") && it.name.endsWith("Assets") }
    .configureEach { dependsOn(copyLicenseNotices) }

dependencies {
    // No AndroidX dependencies: the shell uses platform views only.
}
