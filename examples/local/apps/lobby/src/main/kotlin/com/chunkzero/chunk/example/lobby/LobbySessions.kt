package com.chunkzero.chunk.example.lobby

import com.chunkzero.chunk.example.ExampleSessions
import com.chunkzero.chunk.example.LobbySession
import com.chunkzero.chunk.minestom.ChunkMinestom
import com.chunkzero.chunk.runtime.ChunkProcess
import com.chunkzero.chunk.runtime.SessionProvider
import com.chunkzero.chunk.runtime.SessionType
import net.minestom.server.MinecraftServer

@SessionType("default")
class LobbySessions : SessionProvider<LobbySession> {
    override fun create() = ExampleSessions.lobby()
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
