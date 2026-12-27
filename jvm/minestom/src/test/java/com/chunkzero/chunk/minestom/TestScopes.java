package com.chunkzero.chunk.minestom;

import java.util.concurrent.CompletableFuture;

/** Session scopes for tests in other packages, whose tick thread is the calling thread. */
public final class TestScopes {
    private TestScopes() {}

    public static SessionScope create() {
        var ticks = new TickExecutor();
        ticks.flush();
        return new SessionScope("test", ticks, () -> CompletableFuture.completedFuture(null), null);
    }
}
