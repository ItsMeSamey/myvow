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

val nativeUiSource = file("../.dependencies/kotlin-ui-effective")
val nativeUiRevision = "a5d5cff5ab25bdff58aba3e91b8abf7c02a9154d"
val nativeUiSetup = "Run python3 tools/android-host/prepare-reverb.py from the repository root."
check(nativeUiSource.resolve(".git").exists()) { nativeUiSetup }

fun nativeUiGit(vararg arguments: String): String = providers.exec {
    workingDir(nativeUiSource)
    commandLine(listOf("git", "--no-replace-objects") + arguments)
}.standardOutput.asText.get().trim()

check(file(nativeUiGit("rev-parse", "--show-toplevel")).canonicalFile == nativeUiSource.canonicalFile)
check(nativeUiGit("rev-parse", "HEAD") == nativeUiRevision) { nativeUiSetup }
check(nativeUiGit("status", "--porcelain=v1", "--untracked-files=all").isEmpty()) {
    "The kotlin-ui checkout has local changes."
}
project(":native-ui").projectDir = nativeUiSource
