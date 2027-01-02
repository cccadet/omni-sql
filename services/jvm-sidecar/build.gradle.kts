import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import org.jetbrains.kotlin.gradle.tasks.KotlinCompile

plugins {
    kotlin("jvm") version "2.5.0"
    application
    jacoco
}

group = "dev.omnisql"
version = "0.0.1"

repositories {
    mavenCentral()
}

dependencies {
    // JSON for the stdin/stdout protocol: no hand-written escaping.
    implementation("org.json:json:20260814")
    testImplementation(kotlin("test"))
    // Test only: a real embedded JDBC driver, loaded from its own jar as a
    // user's driver would be.
    testImplementation("com.h2database:h2:2.6.260")
}
application {
    mainClass.set("dev.omnisql.sidecar.MainKt")
}

tasks.withType<KotlinCompile> {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_21)
    }
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(21))
    }
}

tasks.test {
    useJUnitPlatform()
    finalizedBy(tasks.jacocoTestReport)
}

tasks.jacocoTestReport {
    dependsOn(tasks.test)
    reports {
        xml.required.set(true)
        html.required.set(false)
        csv.required.set(false)
    }
}

tasks.jar {
    manifest {
        attributes(
            "Main-Class" to "dev.omnisql.sidecar.MainKt",
        )
    }
    // A real fat jar: the Kotlin stdlib and org.json go inside, so
    // `java -jar` needs nothing else on the class path.
    from(configurations.runtimeClasspath.get().map { if (it.isDirectory) it else zipTree(it) })
    duplicatesStrategy = DuplicatesStrategy.EXCLUDE
    // Signatures of merged jars would no longer match the fat jar's content.
    exclude("META-INF/*.SF", "META-INF/*.DSA", "META-INF/*.RSA", "META-INF/*.EC")
    // No version suffix: the app looks for this fixed name.
    archiveBaseName.set("omni-sql-sidecar")
    archiveVersion.set("")
}