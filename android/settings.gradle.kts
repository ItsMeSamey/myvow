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
val nativeUiRevision = "5e412b7a22cc15bf7888bdef03fd4faf98ce6b56"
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
