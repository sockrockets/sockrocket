plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Keep Android updates in step with desktop and Merlin releases. Reserve
// three digits for both minor and patch (e.g. 0.1.29 maps to 1029).
val workspacePackage = providers.fileContents(rootProject.layout.projectDirectory.file("../Cargo.toml"))
    .asText.get().substringAfter("[workspace.package]").substringBefore("\n[")
val appVersion = requireNotNull(
    Regex("""(?m)^\s*version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"\s*$""").find(workspacePackage)
) { "Expected a numeric workspace package version in Cargo.toml" }.groupValues[1]
val appVersionCode = appVersion.split('.').map { it.toInt() }.let { (major, minor, patch) ->
    require(major < 2100 && minor < 1000 && patch < 1000) { "Version exceeds Android versionCode range" }
    major * 1_000_000 + minor * 1000 + patch
}

android {
    namespace = "app.sockrocket"
    compileSdk = 35

    defaultConfig {
        applicationId = "app.sockrocket"
        minSdk = 26
        targetSdk = 35
        versionCode = appVersionCode
        versionName = appVersion
        ndk {
            abiFilters += listOf("arm64-v8a")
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
            // Keep native code compressed in this single-ABI APK. The build
            // script verifies 16 KiB alignment in the extracted ELF as well.
            useLegacyPackaging = true
            excludes += listOf("**/libboringtun.so", "**/libboringtun-*.so")
        }
    }
}
