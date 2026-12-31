package com.chunkzero.chunk.runtime.control;

import static org.junit.jupiter.api.Assertions.*;

import org.junit.jupiter.api.Test;

import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.util.Map;
import java.util.concurrent.TimeUnit;

class PrivateAddressTest {
    @Test
    void coversLoopbackAndPrivateRangesOnly() throws Exception {
        var cases =
                Map.ofEntries(
                        Map.entry("127.0.0.1", true),
                        Map.entry("10.255.255.255", true),
                        Map.entry("172.16.0.1", true),
                        Map.entry("172.31.255.255", true),
                        Map.entry("172.32.0.1", false),
                        Map.entry("192.168.1.1", true),
                        Map.entry("100.64.0.1", true),
                        Map.entry("100.127.255.255", true),
                        Map.entry("100.128.0.1", false),
                        Map.entry("169.254.169.254", false),
                        Map.entry("0.0.0.0", false),
                        Map.entry("224.0.0.1", false),
                        Map.entry("255.255.255.255", false),
                        Map.entry("8.8.8.8", false),
                        Map.entry("::1", true),
                        Map.entry("fc00::1", true),
                        Map.entry("fdaa::1", true),
                        Map.entry("fe80::1", false),
                        Map.entry("fd00:ec2::254", false),
                        Map.entry("fd20:ce::254", false),
                        Map.entry("fd00:ec2::253", true),
                        Map.entry("::", false),
                        Map.entry("ff02::1", false),
                        Map.entry("2001:db8::1", false));
        for (var entry : cases.entrySet()) {
            var address = InetAddress.getByName(entry.getKey());
            assertEquals(entry.getValue(), PrivateAddress.contains(address), entry.getKey());
            if (address.getAddress().length == 4) {
                assertEquals(
                        entry.getValue(),
                        PrivateAddress.contains(mapped(address)),
                        "mapped " + entry.getKey());
            }
        }
    }

    @Test
    void coreChannelAcceptsPrivateEndpointsOnly() throws Exception {
        for (var endpoint :
                new String[] {
                    "http://127.0.0.1:7070", "http://10.0.0.2:7070", "http://[fd00::1]:7070"
                }) {
            var channel = CoreChannel.open(endpoint);
            try {
                assertEquals(endpoint.substring("http://".length()), channel.authority());
            } finally {
                channel.shutdownNow().awaitTermination(5, TimeUnit.SECONDS);
            }
        }
        for (var endpoint :
                new String[] {
                    "http://203.0.113.1:7070",
                    "http://[2001:db8::1]:7070",
                    "http://169.254.169.254:80",
                    "http://localhost:7070",
                    "http://core.internal:7070",
                    "http://10.0.0.2.nip.io:7070"
                }) {
            assertThrows(
                    IllegalArgumentException.class, () -> CoreChannel.open(endpoint), endpoint);
        }
    }

    @Test
    void coreChannelDialsTheLiteralAddress() throws Exception {
        try (var core = new ServerSocket(0, 1, InetAddress.ofLiteral("127.0.0.1"))) {
            core.setSoTimeout(5000);
            var channel = CoreChannel.open("http://127.0.0.1:" + core.getLocalPort());
            try {
                channel.getState(true);
                try (var accepted = core.accept()) {
                    assertEquals(InetAddress.ofLiteral("127.0.0.1"), accepted.getInetAddress());
                }
            } finally {
                channel.shutdownNow().awaitTermination(5, TimeUnit.SECONDS);
            }
        }
    }

    @Test
    void coreChannelConnectsSoonAfterCoreReturns() throws Exception {
        var loopback = InetAddress.ofLiteral("127.0.0.1");
        int port;
        try (var free = new ServerSocket(0, 1, loopback)) {
            port = free.getLocalPort();
        }
        var channel = CoreChannel.open("http://127.0.0.1:" + port);
        try {
            channel.getState(true);
            // By now gRPC's own backoff has grown to seconds.
            Thread.sleep(3000);
            try (var core = new ServerSocket(port, 1, loopback)) {
                core.setSoTimeout(1000);
                core.accept().close();
            }
        } finally {
            channel.shutdownNow().awaitTermination(5, TimeUnit.SECONDS);
        }
    }

    /**
     * The IPv4-mapped IPv6 form of {@code address}, which {@link InetAddress#getByName} would
     * unwrap.
     */
    private static InetAddress mapped(InetAddress address) throws Exception {
        var bytes = new byte[16];
        bytes[10] = (byte) 0xff;
        bytes[11] = (byte) 0xff;
        System.arraycopy(address.getAddress(), 0, bytes, 12, 4);
        return Inet6Address.getByAddress(null, bytes, -1);
    }
}
