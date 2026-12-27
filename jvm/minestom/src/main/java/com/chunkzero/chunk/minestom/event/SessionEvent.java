package com.chunkzero.chunk.minestom.event;

import com.chunkzero.chunk.minestom.SessionScope;

import net.minestom.server.event.Event;

import org.jetbrains.annotations.NotNull;

/**
 * Session lifecycle notification dispatched synchronously on the process tick thread. Listeners
 * observe lifecycle transitions; asynchronous setup and cleanup belong in the session hooks.
 */
public interface SessionEvent extends Event {
    /** The owning scope, including its session ID. */
    @NotNull
    SessionScope getSession();
}
