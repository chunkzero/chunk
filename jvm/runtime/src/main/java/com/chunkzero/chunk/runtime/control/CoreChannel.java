package com.chunkzero.chunk.runtime.control;

import io.grpc.ConnectivityState;
import io.grpc.ManagedChannel;
import io.grpc.netty.shaded.io.grpc.netty.NettyChannelBuilder;
import io.grpc.netty.shaded.io.netty.channel.ChannelOption;

import org.jetbrains.annotations.ApiStatus;

import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/**
 * Channels to core's sync protocol, which carry messages of up to 16 MiB. While core is away, as
 * when an upgrade replaces it, a channel tries to connect several times a second, since games wait
 * for it.
 */
@ApiStatus.Internal
public final class CoreChannel {
    public static final int MESSAGE_BYTES = 16 * 1024 * 1024;

    private static final int CONNECT_MILLIS = 500;
    private static final long RECONNECT_MILLIS = 100;

    private CoreChannel() {}

    /**
     * A new channel to {@code endpoint}, which must be an HTTP address whose host is a private IP
     * literal. Hostnames are refused without being resolved.
     */
    public static ManagedChannel open(String endpoint) {
        var uri = URI.create(endpoint);
        var address = literal(uri.getHost());
        if (!"http".equals(uri.getScheme())
                || address == null
                || uri.getRawQuery() != null
                || uri.getFragment() != null
                || uri.getUserInfo() != null
                || (uri.getPath() != null && !uri.getPath().isEmpty() && !uri.getPath().equals("/"))
                || uri.getPort() < 1
                || uri.getPort() > 65535
                || !PrivateAddress.contains(address)) {
            throw new IllegalArgumentException(
                    "The core endpoint must be a private IP HTTP address");
        }
        var channel =
                NettyChannelBuilder.forAddress(new InetSocketAddress(address, uri.getPort()))
                        .overrideAuthority(uri.getRawAuthority())
                        .usePlaintext()
                        .maxInboundMessageSize(MESSAGE_BYTES)
                        .keepAliveTime(30, TimeUnit.SECONDS)
                        .keepAliveTimeout(10, TimeUnit.SECONDS)
                        .withOption(ChannelOption.CONNECT_TIMEOUT_MILLIS, CONNECT_MILLIS)
                        .build();
        reconnect(channel);
        return channel;
    }

    /** Cuts gRPC's growing backoff short for as long as {@code channel} is open. */
    private static void reconnect(ManagedChannel channel) {
        var state = channel.getState(false);
        if (state == ConnectivityState.SHUTDOWN) return;
        if (state != ConnectivityState.TRANSIENT_FAILURE) {
            channel.notifyWhenStateChanged(state, () -> reconnect(channel));
            return;
        }
        CompletableFuture.delayedExecutor(RECONNECT_MILLIS, TimeUnit.MILLISECONDS)
                .execute(
                        () -> {
                            channel.resetConnectBackoff();
                            reconnect(channel);
                        });
    }

    /**
     * The address {@code host} spells as an IPv4 or bracketed IPv6 literal, or null for anything
     * else.
     */
    private static InetAddress literal(String host) {
        if (host == null) {
            return null;
        }
        if (host.startsWith("[") && host.endsWith("]")) {
            host = host.substring(1, host.length() - 1);
        }
        try {
            return InetAddress.ofLiteral(host);
        } catch (IllegalArgumentException error) {
            return null;
        }
    }
}
