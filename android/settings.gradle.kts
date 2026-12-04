import java.security.MessageDigest
import java.util.HexFormat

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
val nativeUiRevision = "0c89035943edd2177c7bbef1669957468fec11bc"
val nativeUiEffectiveTree = "98725f18c8950193e22ddc0bd012cf6a802f869c"
val nativeUiPatchSha256 = "5c48433b0f24a406f71d4f499c63d2c0ff9a95e4b720ad93b1728d26e8e43701"
val nativeUiPatch = file("reverb/opaque-dropdown-back.patch")
val nativeUiSetup = "Run python3 tools/android-host/prepare-reverb.py from the repository root."
check(nativeUiPatch.isFile) { "The VOW Reverb patch is missing at $nativeUiPatch." }
val nativeUiActualPatchDigest = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(nativeUiPatch.readBytes()))
check(nativeUiActualPatchDigest == nativeUiPatchSha256) {
    "The VOW Reverb patch does not match its declared SHA-256."
}
check(nativeUiSource.resolve(".git").exists()) { "The effective Reverb checkout is missing. $nativeUiSetup" }

fun nativeUiGit(vararg arguments: String): String = providers.exec {
    workingDir(nativeUiSource)
    commandLine(listOf("git", "--no-replace-objects") + arguments)
}.standardOutput.asText.get().trim()

check(file(nativeUiGit("rev-parse", "--show-toplevel")).canonicalFile == nativeUiSource.canonicalFile) {
    "Reverb must use its own Git worktree. $nativeUiSetup"
}
val nativeUiOrigin = nativeUiGit("show", "-s", "--format=%P%n%T", "HEAD").lines()
check(nativeUiOrigin == listOf(nativeUiRevision, nativeUiEffectiveTree)) {
    "Reverb must contain VOW's patch on upstream $nativeUiRevision with tree $nativeUiEffectiveTree. $nativeUiSetup"
}
check(nativeUiGit("status", "--porcelain=v1", "--untracked-files=all").isEmpty()) {
    "The effective Reverb checkout has local changes."
}
project(":native-ui").projectDir = nativeUiSource
