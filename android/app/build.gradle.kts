import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.PathSensitivity

plugins {
    id("com.android.application")
}

val rustWorkspace = rootProject.layout.projectDirectory.dir("..")
val nativeOutput = layout.buildDirectory.dir("generated/airbridge/jniLibs")
val supportedAbis = listOf("arm64-v8a", "x86_64")

android {
    namespace = "app.smallthings.airbridge"
    compileSdk = 37
    buildToolsVersion = "37.0.0"
    ndkVersion = "29.0.14206865"
    providers.environmentVariable("ANDROID_NDK_HOME").orNull?.let { ndkPath = it }

    defaultConfig {
        applicationId = "app.smallthings.airbridge"
        minSdk = 29
        targetSdk = 35
        versionCode = 7
        versionName = "0.3.1"
        ndk.abiFilters.addAll(supportedAbis)
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets.named("main") {
        jniLibs.srcDir(nativeOutput.get().asFile)
    }
}

kotlin {
    compilerOptions.jvmTarget.set(JvmTarget.JVM_17)
}

val buildRustAndroid = tasks.register<Exec>("buildRustAndroid") {
    group = "build"
    description = "Builds the Rust JNI library for each packaged Android ABI."
    workingDir(rustWorkspace)
    inputs.files(fileTree(rustWorkspace) {
        include("Cargo.toml", "Cargo.lock", ".cargo/**", "crates/airbridge-core/**", "crates/airbridge-android/**")
        exclude("**/target/**")
    }).withPathSensitivity(PathSensitivity.RELATIVE)
    outputs.dir(nativeOutput)
    commandLine(
        "cargo", "ndk",
        *supportedAbis.flatMap { listOf("-t", it) }.toTypedArray(),
        "--platform", "29",
        "-o", nativeOutput.get().asFile.absolutePath,
        "build", "--locked", "--release", "--package", "airbridge-android",
    )
}

tasks.named("preBuild") {
    dependsOn(buildRustAndroid)
}

dependencies {
    implementation(project(":native-ui"))
    implementation("androidx.core:core:1.18.0")
}
