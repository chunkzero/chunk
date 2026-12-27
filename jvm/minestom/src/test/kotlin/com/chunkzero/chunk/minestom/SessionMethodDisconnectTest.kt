package com.chunkzero.chunk.minestom

import chunk.sync.v1.CoreOuterClass.Position
import chunk.sync.v1.Gateway.PlayerIdentity
import chunk.sync.v1.Jvm.JvmDelivery
import chunk.sync.v1.Jvm.JvmDeliveryPhase
import chunk.sync.v1.Jvm.JvmMethodCall
import chunk.sync.v1.Jvm.JvmMethodPhase
import chunk.sync.v1.Jvm.JvmSession
import chunk.sync.v1.Jvm.JvmSessionPhase
import chunk.sync.v1.Jvm.PlayerSetup
import com.chunkzero.chunk.backend.api.BackendValues
import com.chunkzero.chunk.backend.api.JsonType
import com.chunkzero.chunk.backend.api.SessionMethodRef
import com.chunkzero.chunk.minestom.bootstrap.FlatSession
import com.chunkzero.chunk.minestom.internal.GameplayService
import com.chunkzero.chunk.runtime.SessionMethodBinding
import com.chunkzero.chunk.runtime.SessionMethodRegistry
import com.chunkzero.chunk.runtime.SessionProvider
import com.chunkzero.chunk.runtime.SessionRegistry
import com.chunkzero.chunk.runtime.TestHosts
import com.google.protobuf.ByteString
import net.minestom.server.MinecraftServer
import net.minestom.server.network.ConnectionState
import net.minestom.server.network.packet.server.login.LoginSuccessPacket
import net.minestom.server.timer.TaskSchedule
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import tools.jackson.core.type.TypeReference
import java.net.InetSocketAddress
import java.util.UUID
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class SessionMethodDisconnectTest {
    @Test
    fun `a method queued for a player who disconnected before its tick is cancelled`() {
        val server = MinecraftServer.init()
        val minecraft = MinecraftServer.process()
        MinecraftServer.setCompressionThreshold(0)
        minecraft.connection().setPlayerProvider(::ManagedPlayer)
        val ticks = TickExecutor()
        val runs = AtomicInteger()
        val number = JsonType.of(object : TypeReference<Long>() {}, BackendValues::checkInteger)
        val binding =
            SessionMethodBinding(
                SessionMethodRef("lobby", "default", "record", number, number),
                FlatSession::class.java,
            ) { _, input -> runs.incrementAndGet().toLong() + input }
        val manager =
            SessionManager(
                ticks,
                SessionRegistry(mapOf("lobby/default" to SessionProvider { FlatSession() })),
                SessionMethodRegistry(listOf("lobby/default"), listOf(binding)),
            )
        val core = FakeCore()
        val host = TestHosts.linked(manager, core, System::nanoTime)
        val gameplay = GameplayService(manager, host)

        // Pausing gameplay.flush keeps the disconnect unnoticed, as it is until a tick's flush.
        val paused = AtomicBoolean()
        minecraft
            .scheduler()
            .buildTask {
                ticks.flush()
                if (!paused.get()) gameplay.flush()
                TestHosts.sweep(host)
            }.repeat(TaskSchedule.tick(1))
            .schedule()
        server.start(InetSocketAddress("127.0.0.1", 0))
        val socket =
            try {
                core.connect(TestHosts.state(host))
                core.put(
                    "session/lobby",
                    JvmSession
                        .newBuilder()
                        .setSessionType("lobby/default")
                        .setCapacity(2)
                        .build(),
                )
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                while (TestHosts.phase(host, "lobby") != JvmSessionPhase.JVM_SESSION_PHASE_READY) {
                    check(System.nanoTime() < deadline) { "The session never became ready" }
                    Thread.sleep(10)
                }
                val uuid = UUID.randomUUID()
                core.put(
                    "delivery/first",
                    JvmDelivery
                        .newBuilder()
                        .setSession("lobby")
                        .setGeneration(Position.newBuilder().setEpoch(1).setRevision(1))
                        .setPlayer(PlayerIdentity.newBuilder().setPlayerId(uuid.toString()).setDisplayName("player"))
                        .build(),
                )
                val prepared = core.await("first", JvmDeliveryPhase.JVM_DELIVERY_PHASE_PREPARED)
                val setup =
                    PlayerSetup
                        .newBuilder()
                        .setOperationId("first")
                        .setCapability(prepared.capability)
                        .build()
                login(minecraft.server().port, "player", uuid, setup).also {
                    check(it.packet(ConnectionState.LOGIN) is LoginSuccessPacket)
                    it.configure()
                    it.confirmTeleports()
                    core.await("first", JvmDeliveryPhase.JVM_DELIVERY_PHASE_ARRIVED)
                }
            } catch (error: Throwable) {
                core.close()
                gameplay.close()
                minecraft.stop()
                throw error
            }
        try {
            val player = minecraft.connection().onlinePlayers.single()
            paused.set(true)
            socket.close()
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
            while (player.playerConnection.isOnline) {
                check(System.nanoTime() < deadline) { "The disconnect was never noticed" }
                Thread.sleep(10)
            }
            core.put(
                "method/call",
                JvmMethodCall
                    .newBuilder()
                    .setSession("lobby")
                    .setMethod("record")
                    .setArgumentsJson(ByteString.copyFromUtf8("1"))
                    .setDelivery("first")
                    .setDeadlineMs(System.currentTimeMillis() + 30_000)
                    .build(),
            )
            assertEquals(JvmMethodPhase.JVM_METHOD_PHASE_CANCELLED, core.result("call") {}.phase)
            assertEquals(0, runs.get())
            assertTrue(!host.delivery("first")!!.isArrived)
        } finally {
            socket.close()
            core.close()
            gameplay.close()
            minecraft.stop()
        }
    }
}
