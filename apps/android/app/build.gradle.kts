plugins {
    id("com.android.application") version "8.13.2"
    kotlin("android") version "2.2.21"
    kotlin("plugin.compose") version "2.2.21"
}

val releaseSigning = listOf(
    "PADDESK_KEYSTORE",
    "PADDESK_STORE_PASSWORD",
    "PADDESK_KEY_ALIAS",
    "PADDESK_KEY_PASSWORD",
).associateWith { providers.environmentVariable(it).orNull }

android {
    namespace = "com.paddesk.client"
    compileSdk = 36
    buildToolsVersion = "36.0.0"
    ndkVersion = "30.0.16248370"

    defaultConfig {
        applicationId = "com.paddesk.client"
        minSdk = 31
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += "arm64-v8a" }
    }

    buildFeatures {
        compose = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    packaging {
        jniLibs { useLegacyPackaging = false }
    }

    val configuredSigning = if (releaseSigning.values.any { it != null }) {
        require(releaseSigning.values.all { !it.isNullOrBlank() }) {
            "Set all four PADDESK_* signing variables to use a custom keystore."
        }
        signingConfigs.create("padDeskRelease") {
            storeFile = file(releaseSigning.getValue("PADDESK_KEYSTORE")!!)
            storePassword = releaseSigning.getValue("PADDESK_STORE_PASSWORD")
            keyAlias = releaseSigning.getValue("PADDESK_KEY_ALIAS")
            keyPassword = releaseSigning.getValue("PADDESK_KEY_PASSWORD")
        }
    } else {
        signingConfigs.getByName("debug")
    }

    buildTypes {
        release { signingConfig = configuredSigning }
    }
}

kotlin {
    compilerOptions.jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2025.10.01"))
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.activity:activity-compose:1.10.1")
    val cameraX = "1.4.2"
    implementation("androidx.camera:camera-core:$cameraX")
    implementation("androidx.camera:camera-camera2:$cameraX")
    implementation("androidx.camera:camera-lifecycle:$cameraX")
    implementation("androidx.camera:camera-view:$cameraX")
    implementation("com.google.zxing:core:3.5.3")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.9.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.9.4")
    implementation("androidx.core:core-ktx:1.16.0")
    implementation("androidx.annotation:annotation:1.9.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    implementation("net.java.dev.jna:jna:5.19.1@aar")
    testImplementation("junit:junit:4.13.2")
}
