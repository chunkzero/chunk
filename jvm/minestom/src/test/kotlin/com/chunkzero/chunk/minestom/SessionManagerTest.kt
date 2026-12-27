package com.chunkzero.chunk.minestom

import chunk.sync.v1.Jvm.JvmSession
import chunk.sync.v1.Jvm.JvmSessionPhase
import com.chunkzero.chunk.minestom.bootstrap.FlatSession
import com.chunkzero.chunk.minestom.event.SessionCreateEvent
import com.chunkzero.chunk.runtime.TestHosts
import net.minestom.server.MinecraftServer
import net.minestom.server.entity.Player
import net.minestom.server.network.packet.server.SendablePacket
import net.minestom.server.network.player.GameProfile
import net.minestom.server.network.player.PlayerConnection
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertSame
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import java.net.InetSocketAddress
import java.util.UUID
import java.util.concurrent.CompletableFuture
import java.util.function.Supplier

class SessionManagerTest {
    @Test
    fun `resource disposal failure still awaits the leave hook`() {
        val process = MinecraftServer.updateProcess()
        val ticks = TickExecutor()
        val left = CompletableFuture<Void>()
        var leaving = false
        val manager =
            SessionManager(
                ticks,
                mapOf(
                    "game" to
                        Supplier {
                            object : Session() {
                                override fun onCreate(scope: SessionScope) = FlatSession().onCreate(scope)

                                override fun onLeave(player: Player): CompletableFuture<Void> {
                                    leaving = true
                                    return left
                                }
                            }
                        },
                ),
            )
        val game = session("game")
        val host = TestHosts.detached(manager)
        try {
            val created = TestHosts.create(host, "game", game)
            repeat(4) { ticks.flush() }
            created.join()
            val session = manager.get("game")
            val player =
                Player(
                    object : PlayerConnection() {
                        override fun sendPacket(packet: SendablePacket) {}

                        override fun getRemoteAddress() = InetSocketAddress("127.0.0.1", 0)
                    },
                    GameProfile(UUID.randomUUID(), "test"),
                )
            val joined = session.join(player)
            repeat(2) { ticks.flush() }
            joined.join()
            session.scope.own(player, AutoCloseable { error("Disposal failed") })
            val leavingResult = session.leave(player)
            ticks.flush()
            assertTrue(leaving)
            assertFalse(leavingResult.isDone)
            left.complete(null)
            ticks.flush()
            assertTrue(leavingResult.isCompletedExceptionally)
            val ended = TestHosts.finish(host, "game", game)
            repeat(8) { ticks.flush() }
            ended.join()
        } finally {
            left.complete(null)
            process.stop()
        }
    }

    @Test
    fun `readiness and ending await hooks and dispose only the owning session`() {
        val process = MinecraftServer.updateProcess()
        val ticks = TickExecutor()
        val created = CompletableFuture<Void>()
        val finished = CompletableFuture<Void>()
        var disposed = 0
        lateinit var ownedScope: SessionScope
        val manager =
            SessionManager(
                ticks,
                mapOf(
                    "delayed" to
                        Supplier {
                            object : Session() {
                                override fun onCreate(scope: SessionScope): CompletableFuture<Void> {
                                    ownedScope = scope
                                    scope.createInstance()
                                    scope.createInstance()
                                    scope.own(AutoCloseable { disposed++ })
                                    return created
                                }

                                override fun onFinish() = finished
                            }
                        },
                    "flat" to Supplier { FlatSession() },
                    "failed" to
                        Supplier {
                            object : Session() {
                                override fun onCreate(scope: SessionScope) =
                                    CompletableFuture.failedFuture<Void>(IllegalStateException("Creation failed"))
                            }
                        },
                ),
            )

        val host = TestHosts.detached(manager)
        try {
            val first = session("delayed")
            val second = session("flat").toBuilder().setCapacity(32).build()
            assertEquals(0, host.activeCount())
            val pending = TestHosts.create(host, "first", first)
            val independent = TestHosts.create(host, "second", second)
            repeat(4) { ticks.flush() }
            assertFalse(pending.isDone)
            assertEquals(2, host.activeCount())
            assertEquals(JvmSessionPhase.JVM_SESSION_PHASE_READY, independent.join().phase)
            assertEquals(32, independent.join().capacity)
            assertEquals(3, process.instance().instances.size)
            created.complete(null)
            repeat(4) { ticks.flush() }
            assertEquals(JvmSessionPhase.JVM_SESSION_PHASE_READY, pending.join().phase)
            assertEquals(2, host.activeCount())
            val duplicate = TestHosts.create(host, "first", first)
            repeat(2) { ticks.flush() }
            assertEquals(pending.join(), duplicate.join())
            val changed = TestHosts.create(host, "first", first.toBuilder().setCapacity(3).build())
            ticks.flush()
            assertTrue(changed.isCompletedExceptionally)
            val ending = TestHosts.finish(host, "first", first)
            repeat(5) { ticks.flush() }
            assertFalse(ending.isDone)
            assertEquals(2, host.activeCount())
            assertEquals(0, disposed)
            finished.complete(null)
            repeat(5) { ticks.flush() }
            assertEquals(JvmSessionPhase.JVM_SESSION_PHASE_ENDED, ending.join().phase)
            assertEquals(1, host.activeCount())
            assertEquals(1, disposed)
            assertEquals(1, process.instance().instances.size)
            assertFalse(process.eventHandler().children.any { it.name == ownedScope.events.name })
            manager.get("second")
            val staleTask = ownedScope.onTick { error("Disposed task ran") }
            ticks.flush()
            assertTrue(staleTask.isCompletedExceptionally)
            val stopSecond = TestHosts.finish(host, "second", second)
            repeat(8) { ticks.flush() }
            assertTrue(stopSecond.isDone)
            assertEquals(0, host.activeCount())
            val failed = TestHosts.create(host, "failed", session("failed"))
            repeat(8) { ticks.flush() }
            assertTrue(failed.isCompletedExceptionally)
            assertEquals(
                JvmSessionPhase.JVM_SESSION_PHASE_FAILED,
                TestHosts
                    .inventory(host)
                    .sessionsList
                    .single { it.id == "failed" }
                    .phase,
            )
            assertEquals(0, host.activeCount())
            assertEquals(3, TestHosts.inventory(host).sessionsList.size)
        } finally {
            process.stop()
        }
    }

    private fun session(type: String) =
        JvmSession
            .newBuilder()
            .setSessionType(type)
            .setCapacity(2)
            .build()
}
