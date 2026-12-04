import javax.inject.Inject
import org.gradle.process.ExecOperations

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

/** Repository root: the Cargo workspace. */
val cargoWorkspace: File = rootDir.parentFile

/** ABIs packaged into the APK. */
val rustAbis = listOf("arm64-v8a", "x86_64")

/** Builds comlink-ffi for Android with cargo-ndk (needs ANDROID_NDK_HOME). */
abstract class CargoNdkBuild : DefaultTask() {
    @get:Inject abstract val exec: ExecOperations
    @get:Internal abstract val workspace: DirectoryProperty
    @get:Input abstract val abis: ListProperty<String>
    @get:Input abstract val release: Property<Boolean>
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun build() {
        val args = mutableListOf("ndk", "--platform", "26")
        abis.get().forEach { args += listOf("-t", it) }
        args += listOf("-o", outputDir.get().asFile.absolutePath, "build", "-p", "comlink-ffi", "--locked")
        if (release.get()) args += "--release"
        exec.exec {
            workingDir = workspace.get().asFile
            commandLine(listOf("cargo") + args)
        }
    }
}

/** Generates the Kotlin bindings from a host build of comlink-ffi. */
abstract class UniffiBindgen : DefaultTask() {
    @get:Inject abstract val exec: ExecOperations
    @get:Internal abstract val workspace: DirectoryProperty
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun generate() {
        val root = workspace.get().asFile
        exec.exec {
            workingDir = root
            commandLine("cargo", "build", "-p", "comlink-ffi", "--lib", "--locked")
        }
        // The host build of the library, read for its UniFFI metadata.
        val ext = if (System.getProperty("os.name").startsWith("Mac")) "dylib" else "so"
        val lib = root.resolve("target/debug/libcomlink_ffi.$ext")
        exec.exec {
            workingDir = root
            commandLine(
                "cargo", "run", "-p", "comlink-ffi", "--features", "bindgen", "--bin", "uniffi-bindgen", "--locked",
                "--", "generate", "--library", lib.absolutePath, "--language", "kotlin", "--no-format",
                "--out-dir", outputDir.get().asFile.absolutePath,
            )
        }
    }
}

val uniffiBindgen = tasks.register<UniffiBindgen>("uniffiBindgen") {
    workspace.set(cargoWorkspace)
    outputDir.set(layout.buildDirectory.dir("generated/uniffi"))
    outputs.upToDateWhen { false } // cargo decides what to rebuild
}

android {
    namespace = "io.github.jedipunkz.comlink"
    // Compose 1.13 requires API 37.1 (checkAarMetadata).
    compileSdk {
        version = release(37) {
            minorApiLevel = 1
        }
    }

    defaultConfig {
        applicationId = "io.github.jedipunkz.comlink"
        minSdk = 26
        targetSdk = 37
        // CI sets the run number, so that each published APK installs over
        // the previous one.
        versionCode = System.getenv("COMLINK_VERSION_CODE")?.toInt() ?: 1
        versionName = "0.1.0"
    }

    // The release key of published APKs (.github/workflows/release.yml).
    // Without it, release builds are unsigned.
    val keystore = System.getenv("COMLINK_KEYSTORE")
    if (keystore != null) {
        signingConfigs.create("release") {
            storeFile = file(keystore)
            storePassword = System.getenv("COMLINK_KEYSTORE_PASSWORD")
            keyAlias = "comlink"
            keyPassword = System.getenv("COMLINK_KEYSTORE_PASSWORD")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.findByName("release")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }
}

androidComponents {
    onVariants { variant ->
        val name = variant.name.replaceFirstChar { it.uppercase() }
        val cargo = tasks.register<CargoNdkBuild>("cargoNdkBuild$name") {
            workspace.set(cargoWorkspace)
            abis.set(rustAbis)
            // Unoptimized crypto makes SSH handshakes slow, so debug APKs
            // use the release build of the library too.
            release.set(true)
            outputDir.set(layout.buildDirectory.dir("rustJniLibs/${variant.name}"))
            outputs.upToDateWhen { false } // cargo decides what to rebuild
        }
        variant.sources.jniLibs?.addGeneratedSourceDirectory(cargo, CargoNdkBuild::outputDir)
        variant.sources.java?.addGeneratedSourceDirectory(uniffiBindgen, UniffiBindgen::outputDir)
    }
}

dependencies {
    implementation(platform(libs.compose.bom))
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.navigation.compose)
    implementation(libs.compose.ui)
    implementation(libs.compose.material3)
    implementation(libs.compose.material.icons)
    implementation(libs.kotlinx.coroutines.android)
    implementation("${libs.jna.get()}@aar")

    testImplementation(libs.junit)
}
