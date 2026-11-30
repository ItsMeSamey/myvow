pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "VOW"
include(":app", ":native-ui")

val nativeUiSource = file("../.dependencies/kotlin-ui")
val nativeUiRevision = "d663e68db1342d83dcaa6e07a3e4d91791fb855d"
check(nativeUiSource.resolve(".git").exists()) {
    "SmallThingz/kotlin-ui is missing. See android/README.md for the pinned checkout command."
}
val nativeUiHead = providers.exec {
    workingDir(nativeUiSource)
    commandLine("git", "rev-parse", "HEAD")
}.standardOutput.asText.get().trim()
check(nativeUiHead == nativeUiRevision) {
    "SmallThingz/kotlin-ui must be checked out at $nativeUiRevision (found $nativeUiHead)."
}
project(":native-ui").projectDir = nativeUiSource
