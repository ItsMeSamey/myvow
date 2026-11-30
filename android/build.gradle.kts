plugins {
    id("com.android.application") version "9.4.0" apply false
    id("com.android.library") version "9.4.0" apply false
}

project(":native-ui") {
    plugins.withId("com.android.library") {
        extensions.configure<com.android.build.api.dsl.LibraryExtension> {
            buildToolsVersion = "37.0.0"
            sourceSets.named("main") {
                kotlin.directories += rootProject.layout.projectDirectory.dir("native-ui/src/main/kotlin").asFile.absolutePath
            }
        }
    }
}
