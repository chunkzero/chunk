package com.chunkzero.chunk.example.arena

import com.chunkzero.chunk.example.ExampleSessions
import com.chunkzero.chunk.example.generated.ArenaSessionProviders
import com.chunkzero.chunk.example.generated.SessionConfigs
import com.chunkzero.chunk.minestom.ChunkMinestom
import com.chunkzero.chunk.minestom.Session
import com.chunkzero.chunk.runtime.ChunkProcess
import com.chunkzero.chunk.runtime.SessionCreation
import com.chunkzero.chunk.runtime.SessionType
import net.minestom.server.MinecraftServer

@SessionType("default")
class ArenaSessions : ArenaSessionProviders.Default<Session> {
    override fun create(creation: SessionCreation<SessionConfigs.Arena.Default.Config>) =
        ExampleSessions.arena("${creation.config().label()} (${creation.maxPlayers()} slots)")
}

fun main() {
    ChunkProcess.connect().use { chunk ->
        ChunkMinestom.attach(chunk, MinecraftServer.init()).use { minestom ->
            ExampleSessions.register()
            minestom.start()
            chunk.ready()
            chunk.awaitShutdown()
        }
    }
}
