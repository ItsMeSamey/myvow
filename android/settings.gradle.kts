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
val nativeUiRevision = "cbafb22be7ea37ac2d81f6ab1d181abdd85a8b51"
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
