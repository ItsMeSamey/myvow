import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.PathSensitivity

plugins {
    id("com.android.application")
}

val rustWorkspace = rootProject.layout.projectDirectory.dir("..")
val supportedAbis = listOf("arm64-v8a", "x86_64")
val requestedAbi = providers.gradleProperty("vowAndroidAbi").orNull
require(requestedAbi == null || requestedAbi in supportedAbis) {
    "vowAndroidAbi must be arm64-v8a or x86_64."
}
val packagedAbis = requestedAbi?.let { listOf(it) } ?: supportedAbis
val nativeOutput = layout.buildDirectory.dir(
    if (requestedAbi == null) "generated/airbridge/jniLibs"
    else "generated/airbridge/$requestedAbi/jniLibs",
)

apply(from = "../release-signing.gradle")

android {
    namespace = "app.smallthings.airbridge"
    compileSdk = 37
    buildToolsVersion = "37.0.0"
    ndkVersion = "29.0.14206865"
    providers.environmentVariable("ANDROID_NDK_HOME").orNull?.let { ndkPath = it }

    defaultConfig {
        applicationId = "app.itsmesamey.myvow"
        minSdk = 29
        targetSdk = 35
        versionCode = 23
        versionName = "0.1.0"
        ndk.abiFilters.addAll(packagedAbis)
    }

    buildTypes {
        release {
            optimization {
                enable = true
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    val vowHost = project(":native-ui").projectDir.resolve("applications/vow/host/src")
    sourceSets.named("test") { kotlin.directories += vowHost.resolve("test/java").absolutePath }
    sourceSets.named("main") {
        kotlin.directories += vowHost.resolve("main/java").absolutePath
        res.directories += vowHost.resolve("main/res").absolutePath
        jniLibs.srcDir(nativeOutput.get().asFile)
        assets.srcDir(rustWorkspace.dir("crates/airbridge-core/vendor/notices"))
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
    inputs.property("abis", packagedAbis)
    outputs.dir(nativeOutput)
    commandLine(
        "cargo", "ndk",
        *packagedAbis.flatMap { listOf("-t", it) }.toTypedArray(),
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
    testImplementation("junit:junit:4.13.2")
    implementation("androidx.core:core:1.18.0")
}
