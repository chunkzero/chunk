package com.chunkzero.chunk.gradle

import com.google.gson.JsonObject
import com.google.gson.JsonParser
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Path
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class ChunkPluginTest {
    @TempDir
    lateinit var directory: Path

    @Test
    fun `builds independent executable apps with generated catalogs and configuration cache`() {
        fixture()
        app("lobby")
        library("fixture", "shared", "1.0")
        library("fixture", "shared", "2.0")
        directory.resolve("build.gradle.kts").toFile().appendText(
            "\ndependencies { api(\"fixture:shared:1.0\") }\n",
        )
        directory.resolve("apps/lobby/build.gradle.kts").toFile().appendText(
            "\ndependencies { implementation(\"fixture:shared:2.0\") }\n",
        )
        val projects = run("projects")
        assertTrue(projects.output.contains(":apps:lobby"))
        assertEquals(listOf("inspect"), calls())
        run("chunkArtifacts")
        val first = descriptor()
        assertSessionRegistries(first)
        assertEquals(listOf("lobby"), first.getAsJsonArray("apps").map { it.asJsonObject["id"].asString })
        assertFalse(first.toString().contains("kotlin"))
        assertFalse(first.has("classpath"))
        JarFile(first.getAsJsonArray("apps")[0].asJsonObject["jar"].asString).use {
            assertTrue(it.getEntry("fixture/generated/Bindings.class") != null)
            assertEquals(
                "2.0",
                it.getInputStream(it.getEntry("fixture/shared-version.txt")).bufferedReader().readText(),
            )
        }
        JarFile(directory.resolve("build/libs/chunk-backend.jar").toFile()).use {
            assertTrue(it.getEntry("fixture/generated/Bindings.class") != null)
            assertTrue(it.getEntry("META-INF/chunk/app.json") == null)
        }
        val reused = run("chunkArtifacts")
        assertTrue(reused.output.contains("Reusing configuration cache"))
        assertEquals(2, calls().count { it == "gen java" })
        app("arena")
        run("chunkArtifacts")
        assertSessionRegistries(descriptor())
        assertEquals(
            listOf("arena", "lobby"),
            descriptor().getAsJsonArray("apps").map { it.asJsonObject["id"].asString },
        )
        descriptor().getAsJsonArray("apps").forEach { app ->
            JarFile(app.asJsonObject["jar"].asString).use { jar ->
                val expected = if (app.asJsonObject["id"].asString == "lobby") "2.0" else "1.0"
                assertEquals(
                    expected,
                    jar.getInputStream(jar.getEntry("fixture/shared-version.txt")).bufferedReader().readText(),
                )
            }
        }
        run("chunkArtifacts", "-Pchunk.dev=true")
        val dev = descriptor()
        assertSessionRegistries(dev)
        dev.getAsJsonArray("apps").forEach { app ->
            JarFile(
                app.asJsonObject["jar"].asString,
            ).use { assertTrue(it.getEntry("fixture/shared-version.txt") == null) }
            val shared = if (app.asJsonObject["id"].asString == "lobby") "shared-2.0.jar" else "shared-1.0.jar"
            assertTrue(app.asJsonObject.getAsJsonArray("classpath").any { it.asString.endsWith(shared) })
        }
    }

    @Test
    fun `dev descriptors follow runtime classpath order`() {
        fixture()
        app("lobby")
        library("fixture", "alpha", "1.0")
        library("fixture", "beta", "1.0")
        val build = directory.resolve("apps/lobby/build.gradle.kts").toFile()
        val original = build.readText()

        fun order(vararg libraries: String): List<String> {
            build.writeText(
                original +
                    libraries.joinToString("\n", "\ndependencies {\n", "\n}\n") {
                        "implementation(\"fixture:$it:1.0\")"
                    },
            )
            run("chunkArtifacts", "-Pchunk.dev=true")
            return descriptor()
                .getAsJsonArray("apps")[0]
                .asJsonObject
                .getAsJsonArray("classpath")
                .map { it.asString.substringAfterLast('/') }
                .filter { it.startsWith("alpha") || it.startsWith("beta") }
        }
        assertEquals(listOf("alpha-1.0.jar", "beta-1.0.jar"), order("alpha", "beta"))
        assertEquals(listOf("beta-1.0.jar", "alpha-1.0.jar"), order("beta", "alpha"))
    }

    @Test
    fun `Kotlin root builds a facade separately from shared Java classes`() {
        fixture(kotlin = true)
        app("lobby", kotlin = true)
        app("arena")
        run("chunkArtifacts")
        assertSessionRegistries(descriptor())
        val apps = descriptor().getAsJsonArray("apps").associate { it.asJsonObject["id"].asString to it.asJsonObject }
        JarFile(apps.getValue("lobby")["jar"].asString).use {
            assertTrue(it.getEntry("fixture/generated/FacadeKt.class") != null)
            assertTrue(it.getEntry("fixture/generated/Bindings.class") != null)
        }
        JarFile(apps.getValue("arena")["jar"].asString).use {
            assertTrue(it.getEntry("fixture/generated/FacadeKt.class") == null)
            assertTrue(it.getEntry("kotlin/Unit.class") == null)
        }
        assertTrue(calls().contains("gen kotlin"))
        val reused = run("chunkArtifacts")
        assertTrue(reused.output.contains("Reusing configuration cache"), reused.output)
    }

    @Test
    fun `Kotlin applied with a version in the root build enables the facade and checks compiler targets`() {
        fixture(kotlin = true, kotlinInSettings = false)
        app("lobby", kotlin = true)
        run("chunkArtifacts")
        val executable = descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString
        JarFile(executable).use { assertTrue(it.getEntry("fixture/generated/FacadeKt.class") != null) }
        directory.resolve("apps/lobby/build.gradle.kts").toFile().appendText(
            "\nkotlin { compilerOptions { jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_21 } }\n",
        )
        assertTrue(
            runFailure(":apps:lobby:validateChunkJvm")
                .output
                .contains("compileKotlin targets Java 21 but the selected toolchain is 25"),
        )
    }

    @Test
    fun `Kotlin apps depend on the facade when the root applies Kotlin after they are evaluated`() {
        fixture(kotlin = true)
        app("lobby", kotlin = true)
        write(
            "build.gradle.kts",
            """
            plugins { id("com.chunkzero.chunk") }
            java { toolchain.languageVersion = JavaLanguageVersion.of(25) }
            evaluationDependsOn(":apps:lobby")
            apply(plugin = "org.jetbrains.kotlin.jvm")
        """,
        )
        run("chunkArtifacts")
        val executable = descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString
        JarFile(executable).use { assertTrue(it.getEntry("fixture/generated/FacadeKt.class") != null) }
    }

    @Test
    fun `requires explicit compatible toolchains and matching compiler targets`() {
        fixture()
        app("lobby", toolchain = "")
        assertTrue(
            runFailure(":apps:lobby:validateChunkJvm").output.contains("must explicitly configure java.toolchain"),
        )
        app("lobby", toolchain = "java { toolchain.languageVersion = JavaLanguageVersion.of(21) }")
        assertTrue(runFailure(":apps:lobby:validateChunkJvm").output.contains("requires JDK 25 or newer"))
        app("lobby")
        directory.resolve("apps/lobby/build.gradle.kts").toFile().appendText(
            "\ntasks.withType<JavaCompile>().configureEach { options.release = 21 }\n",
        )
        assertTrue(
            runFailure(
                ":apps:lobby:validateChunkJvm",
            ).output.contains("targets Java 21 but the selected toolchain is 25"),
        )
    }

    @Test
    fun `session registry ignores deployment settings and rejects duplicate IDs`() {
        fixture()
        app("lobby")
        run("chunkArtifacts")
        val executable =
            directory.fileSystem
                .getPath(
                    descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString,
                ).toFile()
        val before = executable.readBytes().toList()
        write(
            "apps/lobby/app.ts",
            "export default defineApp({id:'lobby',implementations:{default:{runtime:{maxPlayers:32}}}});",
        )
        run("chunkArtifacts")
        assertEquals(before, executable.readBytes().toList())
        assertSessionRegistries(descriptor())
        write(
            "apps/lobby/src/main/java/Duplicate.java",
            """
            package fixture.lobby;
            @com.chunkzero.chunk.runtime.SessionType("default")
            public final class Duplicate implements com.chunkzero.chunk.runtime.SessionProvider {}
        """,
        )
        assertTrue(runFailure(":apps:lobby:generateChunkSessionRegistry").output.contains("Duplicate session type"))
    }

    @Test
    fun `Java methods compile after clean prerequisites, support generic sessions and reject mismatched contracts`() {
        methodFixture(kotlin = false)
        run("chunkArtifacts")
        assertMethodExecution()
        write(
            "apps/lobby/src/main/java/Base.java",
            """
            package fixture.lobby;
            public abstract class Base<V> {
                protected abstract V result(fixture.generated.Bindings args);
                public V ping(fixture.generated.Bindings args) { return result(args); }
            }
        """,
        )
        write(
            "apps/lobby/src/main/java/Game.java",
            """
            package fixture.lobby;
            public final class Game<T> extends Base<String> implements fixture.generated.Ping {
                protected String result(fixture.generated.Bindings args) { return "echo:" + args.value(); }
            }
        """,
        )
        run("chunkArtifacts")
        assertMethodExecution()
        write(
            "apps/lobby/src/main/java/Game.java",
            """
            package fixture.lobby;
            public final class Game {}
        """,
        )
        assertTrue(runFailure("chunkArtifacts").output.contains("must implement fixture.generated.Ping"))
    }

    @Test
    fun `Kotlin implements generated Java method contracts from a clean build`() {
        methodFixture(kotlin = true)
        run("chunkArtifacts")
        assertMethodExecution()
        assertTrue(run("chunkArtifacts").output.contains("Reusing configuration cache"))
    }

    @Test
    fun `Java configured providers compile from app sources and require the exact declared interface`() {
        configurationFixture(kotlin = false)
        run("chunkArtifacts")
        assertMethodExecution()
        val jar = descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString
        JarFile(jar).use {
            val metadata =
                JsonParser
                    .parseString(
                        it
                            .getInputStream(
                                it.getEntry("META-INF/chunk/session-configurations.json"),
                            ).bufferedReader()
                            .readText(),
                    ).asJsonObject
            assertEquals(
                "fixture.lobby.App",
                metadata.getAsJsonArray("configurations")[0].asJsonObject["provider"].asString,
            )
        }
        val source = directory.resolve("apps/lobby/src/main/java/App.java").toFile()
        source.writeText(
            source
                .readText()
                .replace(
                    "fixture.generated.LobbySessionProviders.Default<Game>",
                    "com.chunkzero.chunk.runtime.ConfiguredSessionProvider<fixture.generated.Bindings, Game>",
                ).replace(
                    "public Game create",
                    "public com.chunkzero.chunk.backend.api.JsonType<fixture.generated.Bindings> configurationType() { return null; } public Game create",
                ),
        )
        assertTrue(
            runFailure(
                "chunkArtifacts",
            ).output.contains("must implement fixture.generated.LobbySessionProviders.Default"),
        )
    }

    @Test
    fun `Kotlin configured providers retain concrete session methods and immutable typed creation input`() {
        configurationFixture(kotlin = true)
        run("chunkArtifacts")
        assertMethodExecution()
    }

    @Test
    fun `Java components link shared module indexes after clean compilation and reject duplicate identities`() {
        componentFixture(kotlin = false)
        run("chunkArtifacts")
        assertComponentExecution()
        assertTrue(run("chunkArtifacts").output.contains("Reusing configuration cache"))
        write(
            "apps/lobby/src/main/java/Duplicate.java",
            """
            package fixture.lobby;
            public final class Duplicate {
                @com.chunkzero.chunk.runtime.Component(com.chunkzero.chunk.runtime.Component.Scope.PROCESS)
                public static fixture.generated.Bindings duplicate() { return new fixture.generated.Bindings("other"); }
            }
            """,
        )
        assertTrue(runFailure("chunkArtifacts").output.contains("Duplicate component identity"))
        write(
            "apps/lobby/src/main/java/Duplicate.java",
            """
            package fixture.lobby;
            public final class Duplicate {
                private static final class Hidden {
                    public static final class Factories {
                        @com.chunkzero.chunk.runtime.Component(com.chunkzero.chunk.runtime.Component.Scope.PROCESS)
                        public static java.time.Clock clock() { return java.time.Clock.systemUTC(); }
                    }
                }
            }
            """,
        )
        assertTrue(runFailure("chunkArtifacts").output.contains("private access"))
    }

    @Test
    fun `Kotlin top level and companion component factories generate real Java calls and reject erased generics`() {
        componentFixture(kotlin = true)
        run("chunkArtifacts")
        assertComponentExecution()
        assertTrue(run("chunkArtifacts").output.contains("Reusing configuration cache"))
        write(
            "apps/lobby/src/main/kotlin/Generic.kt",
            """
            package fixture.lobby
            @com.chunkzero.chunk.runtime.Component(com.chunkzero.chunk.runtime.Component.Scope.SESSION)
            fun generic(): List<String> = emptyList()
            """,
        )
        assertTrue(runFailure("chunkArtifacts").output.contains("must be public static and non-generic"))
    }

    private fun componentFixture(kotlin: Boolean) {
        fixture(kotlin)
        app("lobby", kotlin)
        val repository = File(System.getProperty("chunk.test.repository"))
        for (name in listOf("Component", "ComponentBinding", "ComponentProvider")) {
            write(
                "src/main/java/com/chunkzero/chunk/runtime/$name.java",
                repository.resolve("jvm/runtime/src/main/java/com/chunkzero/chunk/runtime/$name.java").readText(),
            )
        }
        write(
            "src/main/java/org/jetbrains/annotations/ApiStatus.java",
            "package org.jetbrains.annotations; public @interface ApiStatus { @interface Internal {} }",
        )
        write(
            "src/main/java/SharedServices.java",
            """
            package fixture;
            public final class SharedServices {
                @com.chunkzero.chunk.runtime.Component(com.chunkzero.chunk.runtime.Component.Scope.PROCESS)
                public static fixture.generated.Bindings backendValue() { return new fixture.generated.Bindings("shared"); }
            }
            """,
        )
        write(
            "apps/lobby/src/main/java/Verify.java",
            """
            package fixture.lobby;
            public final class Verify {
                private static java.util.Map<Class<?>, com.chunkzero.chunk.runtime.ComponentBinding<?>> bindings;
                public static void run() throws Exception {
                    bindings = new java.util.HashMap<>();
                    var providers = java.util.ServiceLoader.load(com.chunkzero.chunk.runtime.ComponentProvider.class).stream().toList();
                    if (providers.size() != 1) throw new AssertionError("one generated app registry");
                    for (var binding : providers.getFirst().get().components()) bindings.put(binding.type(),binding);
                    if (bindings.size() != 3) throw new AssertionError("expected shared and app factories");
                    System.out.println(((View) create(View.class)).value());
                }
                private static Object create(Class<?> type) throws Exception {
                    var binding = bindings.get(type);
                    var dependencies = new Object[binding.dependencies().size()];
                    for (int i=0; i<dependencies.length; i++) dependencies[i] = create(binding.dependencies().get(i));
                    return binding.factory().create(dependencies);
                }
            }
            """,
        )
        write("apps/lobby/src/main/java/View.java", "package fixture.lobby; public record View(String value) {}")
        write("apps/lobby/src/main/java/Extra.java", "package fixture.lobby; public record Extra(String value) {}")
        if (kotlin) {
            write(
                "apps/lobby/src/main/kotlin/App.kt",
                """
                package fixture.lobby
                import com.chunkzero.chunk.runtime.Component
                @com.chunkzero.chunk.runtime.SessionType("default")
                class Factory : com.chunkzero.chunk.runtime.SessionProvider
                class Services {
                    companion object {
                        @JvmStatic
                        @Component(Component.Scope.PROCESS)
                        fun extra() = Extra("app")
                    }
                }
                @Component(Component.Scope.SESSION)
                fun view(value: fixture.generated.Bindings, extra: Extra) = View(value.value() + ":" + extra.value())
                fun main() { Verify.run() }
                """,
            )
        } else {
            write(
                "apps/lobby/src/main/java/App.java",
                """
                package fixture.lobby;
                import com.chunkzero.chunk.runtime.Component;
                @com.chunkzero.chunk.runtime.SessionType("default")
                public final class App implements com.chunkzero.chunk.runtime.SessionProvider {
                    @Component(Component.Scope.PROCESS)
                    public static Extra extra() { return new Extra("app"); }
                    @Component(Component.Scope.SESSION)
                    public static View view(fixture.generated.Bindings value, Extra extra) { return new View(value.value() + ":" + extra.value()); }
                    public static void main(String[] args) throws Exception { Verify.run(); }
                }
                """,
            )
        }
    }

    private fun assertComponentExecution() {
        val jar = descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString
        val process =
            ProcessBuilder("${System.getProperty("chunk.test.java.home")}/bin/java", "-jar", jar)
                .redirectErrorStream(true)
                .start()
        val output = process.inputStream.bufferedReader().use { it.readText() }
        assertEquals(0, process.waitFor(), output)
        assertEquals("shared:app", output.trim())
    }

    private fun configurationFixture(kotlin: Boolean) {
        methodFixture(kotlin)
        write("configuration-fixture", "")
        val repository = File(System.getProperty("chunk.test.repository"))
        for (name in listOf("SessionCreation", "ConfiguredSessionProvider", "SessionProvider")) {
            write(
                "apps/lobby/src/main/java/com/chunkzero/chunk/runtime/$name.java",
                repository
                    .resolve(
                        "jvm/runtime/src/main/java/com/chunkzero/chunk/runtime/$name.java",
                    ).readText(),
            )
        }
        write(
            "src/main/java/com/chunkzero/chunk/backend/api/JsonType.java",
            "package com.chunkzero.chunk.backend.api; public final class JsonType<T> {}",
        )
        if (kotlin) {
            write(
                "apps/lobby/src/main/kotlin/App.kt",
                """
                package fixture.lobby
                import com.chunkzero.chunk.runtime.SessionCreation
                import fixture.generated.Bindings
                @com.chunkzero.chunk.runtime.SessionType("default")
                class Factory : fixture.generated.LobbySessionProviders.Default<Game> {
                    override fun create(creation: SessionCreation<Bindings>) = Game()
                }
                class Game : fixture.generated.Ping {
                    override fun ping(args: Bindings): String = "echo:" + args.value()
                }
                fun main() { Verify.run(Factory().create(SessionCreation(32, Bindings("ok")))) }
                """,
            )
        } else {
            write(
                "apps/lobby/src/main/java/App.java",
                """
                package fixture.lobby;
                @com.chunkzero.chunk.runtime.SessionType("default")
                public final class App implements fixture.generated.LobbySessionProviders.Default<Game> {
                    public Game create(com.chunkzero.chunk.runtime.SessionCreation<fixture.generated.Bindings> creation) { return new Game(); }
                    public static void main(String[] args) {
                        Verify.run(new App().create(new com.chunkzero.chunk.runtime.SessionCreation<>(32, new fixture.generated.Bindings("ok"))));
                    }
                }
                """,
            )
        }
    }

    private fun methodFixture(kotlin: Boolean) {
        fixture(kotlin)
        app("lobby", kotlin)
        write("method-fixture", "")
        write(
            "apps/lobby/src/main/java/com/chunkzero/chunk/runtime/SessionMethodBinding.java",
            """
            package com.chunkzero.chunk.runtime;
            public final class SessionMethodBinding<S, A, R> {
                private final Class<S> session;
                private final java.util.function.BiFunction<S,A,R> body;
                public SessionMethodBinding(fixture.generated.Ping.Ref<A,R> ref, Class<S> session, java.util.function.BiFunction<S,A,R> body) { this.session=session; this.body=body; }
                public R invoke(Object target, A args) { return body.apply(session.cast(target),args); }
            }
        """,
        )
        write(
            "apps/lobby/src/main/java/com/chunkzero/chunk/runtime/SessionMethodProvider.java",
            """
            package com.chunkzero.chunk.runtime;
            public interface SessionMethodProvider {
                java.util.Collection<SessionMethodBinding<?,?,?>> methods();
            }
        """,
        )
        write(
            "apps/lobby/src/main/java/Verify.java",
            """
            package fixture.lobby;
            public final class Verify {
                @SuppressWarnings("unchecked")
                public static void run(Object session) {
                    var provider=java.util.ServiceLoader.load(com.chunkzero.chunk.runtime.SessionMethodProvider.class).findFirst().orElseThrow();
                    var method=(com.chunkzero.chunk.runtime.SessionMethodBinding<?,fixture.generated.Bindings,String>) provider.methods().iterator().next();
                    System.out.println(method.invoke(session,new fixture.generated.Bindings("ok")));
                }
            }
        """,
        )
        if (kotlin) {
            write(
                "apps/lobby/src/main/kotlin/App.kt",
                """
                package fixture.lobby
                @com.chunkzero.chunk.runtime.SessionType("default")
                class Factory : com.chunkzero.chunk.runtime.SessionProvider {
                    fun create() = Game()
                }
                class Game : fixture.generated.Ping {
                    override fun ping(args: fixture.generated.Bindings): String = "echo:" + args.value()
                }
                fun main() { Verify.run(Factory().create()) }
            """,
            )
        } else {
            write(
                "apps/lobby/src/main/java/App.java",
                """
                package fixture.lobby;
                @com.chunkzero.chunk.runtime.SessionType("default")
                public final class App implements com.chunkzero.chunk.runtime.SessionProvider {
                    public Game create() { return new Game(); }
                    public static void main(String[] args) { Verify.run(new App().create()); }
                }
            """,
            )
            write(
                "apps/lobby/src/main/java/Game.java",
                """
                package fixture.lobby;
                public final class Game implements fixture.generated.Ping {
                    public String ping(fixture.generated.Bindings args) { return "echo:" + args.value(); }
                }
            """,
            )
        }
    }

    private fun assertMethodExecution() {
        val jar = descriptor().getAsJsonArray("apps")[0].asJsonObject["jar"].asString
        JarFile(jar).use {
            val manifest = requireNotNull(it.getEntry("META-INF/chunk/session-methods.json"))
            val metadata = JsonParser.parseString(it.getInputStream(manifest).bufferedReader().readText()).asJsonObject
            assertEquals("ping", metadata.getAsJsonArray("methods")[0].asJsonObject["name"].asString)
        }
        val process =
            ProcessBuilder("${System.getProperty("chunk.test.java.home")}/bin/java", "-jar", jar)
                .redirectErrorStream(true)
                .start()
        val output = process.inputStream.bufferedReader().use { it.readText() }
        assertEquals(0, process.waitFor(), output)
        assertEquals("echo:ok", output.trim())
    }

    private fun fixture(
        kotlin: Boolean = false,
        kotlinInSettings: Boolean = true,
    ) {
        val kotlinVersion = System.getProperty("chunk.kotlin.version")
        val pluginVersion = System.getProperty("chunk.plugin.version")
        val pluginRepository = System.getProperty("chunk.test.plugin.repository")
        val kotlinSettings =
            if (kotlin &&
                kotlinInSettings
            ) {
                "id(\"org.jetbrains.kotlin.jvm\") version \"$kotlinVersion\" apply false"
            } else {
                ""
            }
        val kotlinRoot =
            when {
                !kotlin -> ""
                kotlinInSettings -> "id(\"org.jetbrains.kotlin.jvm\")"
                else -> "id(\"org.jetbrains.kotlin.jvm\") version \"$kotlinVersion\""
            }
        write(
            "settings.gradle.kts",
            """
            import com.chunkzero.chunk.gradle.ChunkSettingsExtension
            pluginManagement { repositories {
                maven { url = uri("$pluginRepository") }
                gradlePluginPortal()
                mavenCentral()
            } }
            plugins {
                $kotlinSettings
                id("com.chunkzero.chunk.settings") version "$pluginVersion"
            }
            extensions.configure<ChunkSettingsExtension> {
                executable.set(file("chunk-fixture").absolutePath)
                javaPackage.set("fixture.generated")
            }
            dependencyResolutionManagement { repositories { maven { url = uri("maven") }; mavenCentral() } }
            rootProject.name = "fixture"
        """,
        )
        write(
            "build.gradle.kts",
            """
            plugins {
                $kotlinRoot
                id("com.chunkzero.chunk")
            }
            java { toolchain.languageVersion = JavaLanguageVersion.of(25) }
        """,
        )
        write(
            "gradle.properties",
            """
            org.gradle.configuration-cache=true
            org.gradle.jvmargs=-Xmx512m
            org.gradle.workers.max=2
            org.gradle.java.installations.paths=${System.getProperty("chunk.test.java.home")}
            kotlin.compiler.execution.strategy=in-process
        """,
        )
        write("chunk.toml", "")
        listOf("backend-client", "backend-client-kotlin").forEach(::module)
        write(
            "chunk-fixture",
            """
            #!/usr/bin/env python3
            import json, pathlib, sys
            root = pathlib.Path(sys.argv[2])
            command = sys.argv[1]
            target = sys.argv[sys.argv.index('--target') + 1] if command == 'gen' else None
            with (root / 'calls.txt').open('a') as log:
                log.write(command + (' ' + target if target else '') + '\n')
            if command == 'inspect':
                apps = sorted(path.parent.name for path in root.glob('apps/*/app.ts'))
                print(json.dumps({'version': 1, 'apps': [
                    {'id': app, 'directory': 'apps/' + app, 'gradle_project': ':apps:' + app,
                     'sessions': {'default': {'machine_profile': 'large', 'capacity': 32}}
                     if 'implementations' in (root / 'apps' / app / 'app.ts').read_text() else {}}
                    for app in apps]}))
            elif command == 'gen':
                output = pathlib.Path(sys.argv[sys.argv.index('--output') + 1])
                backend = pathlib.Path(sys.argv[sys.argv.index('--backend-output') + 1])
                files = {
                    'java/fixture/generated/Bindings.java': 'package fixture.generated; public record Bindings(String value) {}',
                    'java-client/fixture/generated/Client.java': 'package fixture.generated; public final class Client { public static Bindings value() { return new Bindings("ok"); } }',
                }
                if target == 'kotlin':
                    files['kotlin/fixture/generated/Facade.kt'] = 'package fixture.generated\nsuspend fun value(): Bindings = Client.value()\n'
                methods = []
                configurations = []
                if (root / 'method-fixture').is_file():
                    files['java/fixture/generated/Ping.java'] = 'package fixture.generated; public interface Ping { String ping(Bindings args); record Ref<A,R>() {} Ref<Bindings,String> REF = new Ref<>(); }'
                    methods = [{'app':'lobby','session':'default','name':'ping','interface':'fixture.generated.Ping','binary_interface':'fixture.generated.Ping','function':'ping','arguments':{'type':'object','fields':{}},'result':{'type':'string'}}]
                if (root / 'configuration-fixture').is_file():
                    files['java-session/lobby/fixture/generated/LobbySessionProviders.java'] = 'package fixture.generated; public final class LobbySessionProviders { public interface Default<S> extends com.chunkzero.chunk.runtime.ConfiguredSessionProvider<Bindings, S> { default com.chunkzero.chunk.backend.api.JsonType<Bindings> configurationType() { return null; } } }'
                    configurations = [{'app':'lobby','session':'default','interface':'fixture.generated.LobbySessionProviders.Default','binary_interface':'fixture.generated.LobbySessionProviders${'$'}Default','configuration':{'type':'object','fields':{'value':{'schema':{'type':'string'}}}}}]
                for name, content in files.items():
                    path = output / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(content)
                backend.mkdir(parents=True, exist_ok=True)
                (backend / 'contract.json').write_text('{}')
                (output / 'session-methods.json').write_text(json.dumps({'version': 1, 'methods': methods}))
                (output / 'session-configurations.json').write_text(json.dumps({'version': 1, 'configurations': configurations}))
            else:
                raise SystemExit('Unexpected command: ' + command)
        """,
        )
        check(directory.resolve("chunk-fixture").toFile().setExecutable(true))
    }

    private fun app(
        id: String,
        kotlin: Boolean = false,
        toolchain: String = "java { toolchain.languageVersion = JavaLanguageVersion.of(25) }",
    ) {
        write("apps/$id/app.ts", "export default defineApp({id:'$id'});")
        val kotlinPlugin = if (kotlin) "id(\"org.jetbrains.kotlin.jvm\")" else ""
        write(
            "apps/$id/build.gradle.kts",
            """
            plugins {
                $kotlinPlugin
                id("com.chunkzero.chunk")
            }
            $toolchain
            application { mainClass = "fixture.$id.App${if (kotlin) "Kt" else ""}" }
        """,
        )
        write(
            "apps/$id/src/main/java/com/chunkzero/chunk/runtime/SessionType.java",
            """
            package com.chunkzero.chunk.runtime;
            @java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.RUNTIME)
            @java.lang.annotation.Target(java.lang.annotation.ElementType.TYPE)
            public @interface SessionType {
                String value();
            }
        """,
        )
        write(
            "apps/$id/src/main/java/com/chunkzero/chunk/runtime/SessionProvider.java",
            """
            package com.chunkzero.chunk.runtime;
            public interface SessionProvider {}
        """,
        )
        if (kotlin) {
            write(
                "apps/$id/src/main/kotlin/App.kt",
                """
                package fixture.$id
                @com.chunkzero.chunk.runtime.SessionType("default")
                class Factory : com.chunkzero.chunk.runtime.SessionProvider
                fun main(args: Array<String>) {}
                suspend fun result(): fixture.generated.Bindings = fixture.generated.value()
            """,
            )
        } else {
            write(
                "apps/$id/src/main/java/App.java",
                """
                package fixture.$id;
                @com.chunkzero.chunk.runtime.SessionType("default")
                public final class App implements com.chunkzero.chunk.runtime.SessionProvider {
                    public static void main(String[] args) {}
                    public fixture.generated.Bindings value() { return fixture.generated.Client.value(); }
                }
            """,
            )
        }
    }

    private fun module(name: String) {
        val version = System.getProperty("chunk.plugin.version")
        library("com.chunkzero.chunk", name, version)
    }

    private fun library(
        group: String,
        name: String,
        version: String,
    ) {
        val path = "maven/${group.replace('.', '/')}/$name/$version/$name-$version"
        write(
            "$path.pom",
            """
            <project><modelVersion>4.0.0</modelVersion><groupId>$group</groupId>
            <artifactId>$name</artifactId><version>$version</version></project>
        """,
        )
        JarOutputStream(directory.resolve("$path.jar").toFile().outputStream()).use { jar ->
            if (group == "fixture" && name == "shared") {
                jar.putNextEntry(java.util.jar.JarEntry("fixture/shared-version.txt"))
                jar.write(version.toByteArray())
                jar.closeEntry()
            }
        }
    }

    private fun write(
        path: String,
        content: String,
    ) {
        val file = directory.resolve(path).toFile()
        file.parentFile.mkdirs()
        file.writeText(content.trimIndent() + "\n")
    }

    private fun runner(vararg arguments: String) =
        GradleRunner
            .create()
            .withProjectDir(directory.toFile())
            .withArguments(*arguments, "--console=plain", "--stacktrace")

    private fun run(vararg arguments: String) = runner(*arguments).build()

    private fun runFailure(vararg arguments: String) = runner(*arguments).buildAndFail()

    private fun calls() = directory.resolve("calls.txt").toFile().readLines()

    private fun assertSessionRegistries(artifacts: JsonObject) {
        assertEquals(4, artifacts["version"].asInt)
        artifacts.getAsJsonArray("apps").forEach { app ->
            assertEquals(listOf("default"), app.asJsonObject.getAsJsonArray("sessions").map { it.asString })
            JarFile(app.asJsonObject["jar"].asString).use { jar ->
                assertTrue(jar.getJarEntry("META-INF/chunk/app.json") == null)
                val entry =
                    requireNotNull(jar.getJarEntry("META-INF/services/com.chunkzero.chunk.runtime.SessionProvider"))
                val providers = jar.getInputStream(entry).bufferedReader().use { it.readLines() }
                assertEquals(1, providers.size)
                assertTrue(jar.getJarEntry(providers.single().replace('.', '/') + ".class") != null)
                val main = requireNotNull(jar.manifest.mainAttributes.getValue("Main-Class"))
                assertTrue(jar.getJarEntry(main.replace('.', '/') + ".class") != null)
            }
        }
    }

    private fun descriptor(): JsonObject =
        JsonParser
            .parseString(
                directory.resolve(".chunk/build/jvm/artifacts.json").toFile().readText(),
            ).asJsonObject
}
