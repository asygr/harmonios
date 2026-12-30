#include "darwin_errno.h"
#include "guest_files.h"
#include "guest_network.h"

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <string>
#include <thread>
#include <vector>
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

// guest_files.cpp also supplies the descriptor close callback under test.
extern "C" void hm_guest_console(const void *, uint32_t, const uint8_t *, size_t) {}
extern "C" void hm_hw_log_str(const char *) {}
extern "C" int hm_bt_hci_open_endpoint(bool, int) { return -1; }
extern "C" int hm_camera_open_stream(int, int) { return -1; }
extern "C" int hm_camera_open_encoder(int) { return -1; }
extern "C" bool hm_iokit_resolve_disk_node(const char *, bool *, uint32_t *, uint8_t *, size_t)
{
    return false;
}
extern "C" uint32_t hm_guest_copy_out(const void *, uint64_t, const uint8_t *, size_t)
{
    return 14;
}

// The loopback fixture has no mapped guest memory.
extern "C" bool hm_guest_range_writable(const void *, uint64_t, uint64_t)
{
    return false;
}

namespace {
constexpr uint32_t kGuestPollIn = 0x01;
constexpr uint32_t kGuestPollOut = 0x04;
constexpr uint32_t kGuestPollErr = 0x08;
constexpr uint32_t kGuestPollHup = 0x10;
constexpr uint32_t kGuestPollNval = 0x20;

void Require(bool condition, const std::string &message)
{
    if (!condition) {
        std::cerr << "native_network failure: " << message << '\n';
        std::exit(1);
    }
}

class EchoServer {
public:
    EchoServer()
    {
        listener_ = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        Require(listener_ >= 0, "create loopback listener");
        sockaddr_in address {};
        address.sin_family = AF_INET;
        address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        address.sin_port = 0;
        Require(bind(listener_, reinterpret_cast<const sockaddr *>(&address),
            sizeof(address)) == 0, "bind loopback listener");
        Require(listen(listener_, 1) == 0, "listen on loopback");
        socklen_t length = sizeof(address);
        Require(getsockname(listener_, reinterpret_cast<sockaddr *>(&address),
            &length) == 0 && length == sizeof(address), "read ephemeral listener port");
        port_ = ntohs(address.sin_port);
        thread_ = std::thread([this] { Run(); });
    }

    ~EchoServer()
    {
        if (thread_.joinable()) thread_.join();
        if (listener_ >= 0) close(listener_);
    }

    uint16_t port() const { return port_; }
    int error() const { return error_; }
    void Wait()
    {
        if (thread_.joinable()) thread_.join();
    }

private:
    void Run()
    {
        int peer = -1;
        do {
            peer = accept(listener_, nullptr, nullptr);
        } while (peer < 0 && errno == EINTR);
        if (peer < 0) {
            error_ = errno;
            return;
        }
        const timeval timeout {5, 0};
        setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
        setsockopt(peer, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));
        uint8_t buffer[113];
        for (;;) {
            const ssize_t count = recv(peer, buffer, sizeof(buffer), 0);
            if (count < 0 && errno == EINTR) continue;
            if (count < 0) {
                error_ = errno;
                break;
            }
            if (count == 0) break;
            size_t sent = 0;
            while (sent < static_cast<size_t>(count)) {
                const ssize_t step = send(peer, buffer + sent,
                    static_cast<size_t>(count) - sent, MSG_NOSIGNAL);
                if (step < 0 && errno == EINTR) continue;
                if (step <= 0) {
                    error_ = step < 0 ? errno : EPIPE;
                    break;
                }
                sent += static_cast<size_t>(step);
            }
            if (error_) break;
        }
        close(peer);
    }

    int listener_ = -1;
    uint16_t port_ = 0;
    int error_ = 0;
    std::thread thread_;
};

HmNetAddress Loopback(uint16_t port)
{
    HmNetAddress address {};
    address.family = 2;
    address.address[0] = 127;
    address.address[3] = 1;
    address.port = port;
    return address;
}

int CreateGuestSocket()
{
    int32_t descriptor = -1;
    Require(hm_guest_net_socket_create(nullptr, 2, 1, 0, &descriptor) == 0 &&
        descriptor >= 0, "backend socket(AF_INET, SOCK_STREAM)");
    return descriptor;
}

void SetBlocking(int descriptor, bool blocked)
{
    uint64_t flags = ~0ull;
    Require(hm_guest_net_fcntl(nullptr, descriptor, 4,
        blocked ? 0 : 4, &flags) == 0 && flags == 0, "F_SETFL translation");
    Require(hm_guest_net_fcntl(nullptr, descriptor, 3, 0, &flags) == 0,
        "F_GETFL host call");
    Require(flags == (blocked ? 0ull : 4ull), "guest exposes only O_NONBLOCK");
}

int32_t SocketError(int descriptor)
{
    int32_t value = -1;
    Require(hm_guest_net_socket_error(nullptr, descriptor, &value) == 0,
        "getsockopt(SO_ERROR) host call");
    return value;
}

// NetPoll now carries a write-readiness hint for EVFILT_WRITE when POLLOUT
// is present. It reflects the host SO_SNDBUF capacity (not exact free space),
// including when a refused connect is also reported writable. A readiness
// notification alone does not establish connect success: SO_ERROR below does.
void RequireWritePollHint(int descriptor, const HmNetPollFd &item,
    const std::string &context)
{
    if ((item.revents & kGuestPollOut) == 0) {
        Require(item.data == 0, context + ": no POLLOUT means no write hint");
        return;
    }
    int sndbuf = 0;
    socklen_t length = sizeof(sndbuf);
    Require(getsockopt(descriptor, SOL_SOCKET, SO_SNDBUF, &sndbuf, &length) == 0 &&
        length == sizeof(sndbuf) && sndbuf > 0, context + ": host SO_SNDBUF");
    Require(item.data == sndbuf, context + ": NetPoll SO_SNDBUF hint");
}

void FinishNonblockingConnect(int descriptor)
{
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
    for (;;) {
        HmNetPollFd waiting {descriptor, kGuestPollOut, 0, 0, 0};
        uint32_t ready = 0;
        const int remaining = static_cast<int>(std::max<int64_t>(0,
            std::chrono::duration_cast<std::chrono::milliseconds>(
                deadline - std::chrono::steady_clock::now()).count()));
        const uint32_t error = hm_guest_net_poll(nullptr, &waiting, 1, remaining, &ready);
        if (error == 4) continue;
        Require(error == 0 && ready == 1 &&
            (waiting.revents & (kGuestPollOut | kGuestPollErr | kGuestPollHup)) != 0 &&
            (waiting.revents & kGuestPollNval) == 0,
            "nonblocking connect NetPoll completion");
        RequireWritePollHint(descriptor, waiting, "nonblocking connect completion");
        break;
    }
    Require(SocketError(descriptor) == 0, "nonblocking connect completed successfully");
    Require(SocketError(descriptor) == 0, "successful SO_ERROR remains clear without a new error");
}

void TestErrnoMapping()
{
    Require(HmDarwinError(EAGAIN) == 35, "EAGAIN");
    Require(HmDarwinError(EINPROGRESS) == 36, "EINPROGRESS");
    Require(HmDarwinError(EALREADY) == 37, "EALREADY");
    Require(HmDarwinError(ENOTSOCK) == 38, "ENOTSOCK");
    Require(HmDarwinError(EDESTADDRREQ) == 39, "EDESTADDRREQ");
    Require(HmDarwinError(EMSGSIZE) == 40, "EMSGSIZE");
    Require(HmDarwinError(EPROTOTYPE) == 41, "EPROTOTYPE");
    Require(HmDarwinError(ENOPROTOOPT) == 42, "ENOPROTOOPT");
    Require(HmDarwinError(EPROTONOSUPPORT) == 43, "EPROTONOSUPPORT");
    Require(HmDarwinError(EOPNOTSUPP) == 102, "EOPNOTSUPP");
    Require(HmDarwinError(EAFNOSUPPORT) == 47, "EAFNOSUPPORT");
    Require(HmDarwinError(EADDRINUSE) == 48, "EADDRINUSE");
    Require(HmDarwinError(EADDRNOTAVAIL) == 49, "EADDRNOTAVAIL");
    Require(HmDarwinError(ENETDOWN) == 50, "ENETDOWN");
    Require(HmDarwinError(ENETUNREACH) == 51, "ENETUNREACH");
    Require(HmDarwinError(ENETRESET) == 52, "ENETRESET");
    Require(HmDarwinError(ECONNABORTED) == 53, "ECONNABORTED");
    Require(HmDarwinError(ECONNRESET) == 54, "ECONNRESET");
    Require(HmDarwinError(ENOBUFS) == 55, "ENOBUFS");
    Require(HmDarwinError(EISCONN) == 56, "EISCONN");
    Require(HmDarwinError(ENOTCONN) == 57, "ENOTCONN");
    Require(HmDarwinError(ESHUTDOWN) == 58, "ESHUTDOWN");
    Require(HmDarwinError(ETIMEDOUT) == 60, "ETIMEDOUT");
    Require(HmDarwinError(ECONNREFUSED) == 61, "ECONNREFUSED");
    Require(HmDarwinError(EHOSTUNREACH) == 65, "EHOSTUNREACH");
}

void TestValidation()
{
    int32_t descriptor = -1;
    Require(hm_guest_net_socket_create(nullptr, 99, 1, 0, &descriptor) == 47,
        "unsupported address family rejected");
    Require(hm_guest_net_socket_create(nullptr, 30, 1, 0, &descriptor) == 0 && descriptor >= 0,
        "IPv6 stream socket supported");
    Require(hm_guest_close(nullptr, descriptor) == 0, "close IPv6 validation socket");
    descriptor = -1;
    Require(hm_guest_net_socket_create(nullptr, 2, 2, 0, &descriptor) == 0 && descriptor >= 0,
        "IPv4 datagram socket supported");
    Require(hm_guest_close(nullptr, descriptor) == 0, "close datagram validation socket");
    descriptor = -1;
    Require(hm_guest_net_socket_create(nullptr, 2, 3, 0, &descriptor) == 41,
        "unsupported socket type rejected");
    Require(hm_guest_net_socket_create(nullptr, 2, 1, 1, &descriptor) == 43,
        "unsupported protocol rejected");
    const int socket = CreateGuestSocket();
    const auto address = Loopback(9);
    auto wrongFamily = address;
    wrongFamily.family = 99;
    Require(hm_guest_net_connect(nullptr, socket, &wrongFamily) == 47,
        "address family converted explicitly");
    auto scoped = address;
    scoped.scope_id = 1;
    Require(hm_guest_net_connect(nullptr, socket, &scoped) == 22,
        "IPv4 scope rejected");
    size_t count = 99;
    const uint8_t byte = 1;
    Require(hm_guest_net_send(nullptr, socket, &byte, 1, 0x80000000U,
        nullptr, &count) == 22 && count == 0, "unknown send flag rejected");
    uint8_t receivedByte = 0;
    Require(hm_guest_net_receive(nullptr, socket, &receivedByte, 1, 0x80000000U,
        nullptr, &count) == 22 && count == 0, "unknown receive flag rejected");
    Require(hm_guest_close(nullptr, socket) == 0, "close validation socket");
}

void TestConnectRefused()
{
    const int reservation = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    Require(reservation >= 0, "create refused-port reservation");
    sockaddr_in native {};
    native.sin_family = AF_INET;
    native.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    Require(bind(reservation, reinterpret_cast<const sockaddr *>(&native),
        sizeof(native)) == 0, "bind refused-port reservation");
    socklen_t length = sizeof(native);
    Require(getsockname(reservation, reinterpret_cast<sockaddr *>(&native),
        &length) == 0, "read refused-port reservation");
    const uint16_t port = ntohs(native.sin_port);
    close(reservation);

    const int descriptor = CreateGuestSocket();
    const auto address = Loopback(port);
    const uint32_t error = hm_guest_net_connect(nullptr, descriptor, &address);
    Require(error == 61, "loopback connect refused returned Darwin errno " +
        std::to_string(error) + " instead of 61");
    Require(hm_guest_close(nullptr, descriptor) == 0, "close refused socket");
}

void TestReadiness()
{
    const int closed = CreateGuestSocket();
    Require(hm_guest_close(nullptr, closed) == 0, "close POLLNVAL fixture");
    HmNetPollFd invalid[] = {
        {closed, kGuestPollIn | kGuestPollOut, 0, 0, -1},
        {-7, kGuestPollIn | kGuestPollOut, 0, 0, -1},
    };
    uint32_t ready = 99;
    Require(hm_guest_net_poll(nullptr, invalid, 2, 0, &ready) == 0 && ready == 1,
        "POLLNVAL and negative descriptor ready count");
    Require(invalid[0].revents == kGuestPollNval && invalid[0].data == 0 &&
        invalid[0].reserved == 0, "closed descriptor reports POLLNVAL");
    Require(invalid[1].revents == 0 && invalid[1].data == 0 && invalid[1].reserved == 0,
        "negative descriptor is ignored");

    const int reservation = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    Require(reservation >= 0, "create asynchronous refused-port reservation");
    sockaddr_in native {};
    native.sin_family = AF_INET;
    native.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    Require(bind(reservation, reinterpret_cast<const sockaddr *>(&native),
        sizeof(native)) == 0, "bind asynchronous refused-port reservation");
    socklen_t length = sizeof(native);
    Require(getsockname(reservation, reinterpret_cast<sockaddr *>(&native),
        &length) == 0, "read asynchronous refused reservation port");
    const uint16_t port = ntohs(native.sin_port);
    close(reservation);

    const int descriptor = CreateGuestSocket();
    SetBlocking(descriptor, false);
    const auto address = Loopback(port);
    const uint32_t connectResult = hm_guest_net_connect(nullptr, descriptor, &address);
    Require(connectResult == 36, "asynchronous refused connect starts with EINPROGRESS, got " +
        std::to_string(connectResult));
    HmNetPollFd completed {descriptor, kGuestPollOut, 0, 0, -1};
    ready = 0;
    Require(hm_guest_net_poll(nullptr, &completed, 1, 5000, &ready) == 0 && ready == 1 &&
        (completed.revents & (kGuestPollOut | kGuestPollErr | kGuestPollHup)) != 0 &&
        (completed.revents & kGuestPollNval) == 0,
        "asynchronous refused connect readiness");
    RequireWritePollHint(descriptor, completed, "asynchronous refused connect readiness");
    Require(SocketError(descriptor) == 61, "asynchronous refused SO_ERROR is Darwin 61");
    Require(SocketError(descriptor) == 0, "pending refused SO_ERROR is read-and-clear");
    Require(hm_guest_close(nullptr, descriptor) == 0, "close asynchronous refused socket");
    std::cout << "Native readiness: revents, POLLNVAL, negative fd, asynchronous "
        "SO_ERROR=61 and read-clear passed\n";
}

void TestLoopbackEcho()
{
    EchoServer server;
    const int descriptor = CreateGuestSocket();
    SetBlocking(descriptor, false);
    const auto address = Loopback(server.port());
    const uint32_t connectResult = hm_guest_net_connect(nullptr, descriptor, &address);
    Require(connectResult == 0 || connectResult == 36,
        "nonblocking connect returned unexpected errno " + std::to_string(connectResult));
    const std::string connectObservation = connectResult == 36 ?
        "EINPROGRESS (Darwin errno 36)" : "immediate success (Darwin errno 0)";
    if (connectResult == 36) FinishNonblockingConnect(descriptor);
    Require(SocketError(descriptor) == 0, "connected socket has no pending SO_ERROR");
    Require(SocketError(descriptor) == 0, "connected SO_ERROR remains clear");

    // Exercise the established socket's EVFILT_WRITE hint even on hosts
    // where connect completes immediately rather than using the poll path.
    HmNetPollFd writable {descriptor, kGuestPollOut, 0, 0, -1};
    uint32_t writableCount = 0;
    Require(hm_guest_net_poll(nullptr, &writable, 1, 5000, &writableCount) == 0 &&
        writableCount == 1 && (writable.revents & kGuestPollOut) != 0 &&
        (writable.revents & (kGuestPollErr | kGuestPollHup | kGuestPollNval)) == 0,
        "connected socket write readiness");
    RequireWritePollHint(descriptor, writable, "connected socket write readiness");

    HmNetPollFd initiallyQuiet {descriptor, kGuestPollIn, 0, 0, -1};
    uint32_t ready = 99;
    Require(hm_guest_net_poll(nullptr, &initiallyQuiet, 1, 0, &ready) == 0 &&
        ready == 0 && initiallyQuiet.revents == 0 && initiallyQuiet.data == 0,
        "connected socket with no input has an empty short poll result");

    uint8_t byte = 0;
    size_t count = 99;
    const uint32_t wouldBlock = hm_guest_net_receive(nullptr, descriptor,
        &byte, 1, 0, nullptr, &count);
    Require(wouldBlock == 35 && count == 0,
        "connected nonblocking receive exposed EAGAIN, got " + std::to_string(wouldBlock));
    SetBlocking(descriptor, true);
    const timeval timeout {5, 0};
    Require(setsockopt(descriptor, SOL_SOCKET, SO_RCVTIMEO,
        &timeout, sizeof(timeout)) == 0 && setsockopt(descriptor, SOL_SOCKET,
        SO_SNDTIMEO, &timeout, sizeof(timeout)) == 0, "set test I/O timeouts");

    std::vector<uint8_t> payload(16384);
    for (size_t index = 0; index < payload.size(); ++index) {
        payload[index] = static_cast<uint8_t>((index * 31 + 7) & 0xff);
    }
    std::vector<uint8_t> echoed(payload.size());
    size_t sent = 0;
    size_t received = 0;
    // Convert a real peer while the echo connection is still alive. macOS does
    // not fill recvfrom's TCP source and can reject getpeername after teardown.
    while (sent == 0) {
        const uint32_t error = hm_guest_net_send(nullptr, descriptor,
            payload.data(), 1, 0, nullptr, &count);
        if (error == 4) continue;
        Require(error == 0 && count == 1, "initial backend send");
        sent = count;
    }
    HmNetPollFd readReady {descriptor, kGuestPollIn, 0, 0, -1};
    ready = 0;
    Require(hm_guest_net_poll(nullptr, &readReady, 1, 5000, &ready) == 0 &&
        ready == 1 && (readReady.revents & kGuestPollIn) != 0 && readReady.data == 1,
        "NetPoll FIONREAD reports the one echoed byte");
    HmNetAddress from {};
    while (received == 0) {
        const uint32_t error = hm_guest_net_receive(nullptr, descriptor,
            echoed.data(), 1, 0, &from, &count);
        if (error == 4) continue;
        Require(error == 0 && count == 1,
            "initial backend receive errno=" + std::to_string(error));
        received = count;
    }
    Require(from.family == 2 && from.port == server.port() && from.scope_id == 0 &&
        from.address[0] == 127 && from.address[1] == 0 && from.address[2] == 0 &&
        from.address[3] == 1, "recvfrom host-to-guest IPv4 conversion");
    for (size_t index = 4; index < 16; ++index) {
        Require(from.address[index] == 0, "reserved guest address bytes cleared");
    }

    while (sent < payload.size()) {
        // Vary each request size to exercise backend read/write-style partial IO.
        const size_t request = std::min(payload.size() - sent, sent % 11 + 1);
        const uint32_t error = hm_guest_net_send(nullptr, descriptor,
            payload.data() + sent, request, 0, nullptr, &count);
        if (error == 4) continue;
        Require(error == 0 && count > 0 && count <= request,
            "partial backend send errno=" + std::to_string(error));
        sent += count;
    }
    Require(hm_guest_net_shutdown(nullptr, descriptor, 1) == 0,
        "shutdown guest write side");

    while (received < echoed.size()) {
        const size_t request = std::min<size_t>(5, echoed.size() - received);
        const uint32_t error = hm_guest_net_receive(nullptr, descriptor,
            echoed.data() + received, request, 0, nullptr, &count);
        if (error == 4) continue;
        Require(error == 0 && count > 0 && count <= request,
            "partial backend receive errno=" + std::to_string(error) +
            " received=" + std::to_string(received) + " count=" + std::to_string(count));
        received += count;
    }
    Require(echoed == payload, "complete TCP echo matched");
    Require(hm_guest_close(nullptr, descriptor) == 0, "close guest-owned host descriptor");
    Require(hm_guest_net_send(nullptr, descriptor, payload.data(), 1, 0,
        nullptr, &count) == 9, "closed descriptor returns EBADF");
    server.Wait();
    Require(server.error() == 0, "echo server errno=" + std::to_string(server.error()));

    std::cout << "Nonblocking connect observed: " << connectObservation << '\n';
    std::cout << "Native network: loopback echo=" << payload.size() <<
        " bytes; refused=61; address conversion, partial send/recv, "
        "backend read/write and close passed\n";
}
}

int main()
{
    static_assert(sizeof(HmNetAddress) == 24, "HmNetAddress C ABI size");
    static_assert(offsetof(HmNetAddress, port) == 18, "HmNetAddress port offset");
    static_assert(offsetof(HmNetAddress, scope_id) == 20, "HmNetAddress scope offset");
    static_assert(sizeof(HmNetPollFd) == 24, "HmNetPollFd C ABI size");
    static_assert(offsetof(HmNetPollFd, descriptor) == 0, "HmNetPollFd descriptor offset");
    static_assert(offsetof(HmNetPollFd, events) == 4, "HmNetPollFd events offset");
    static_assert(offsetof(HmNetPollFd, revents) == 8, "HmNetPollFd revents offset");
    static_assert(offsetof(HmNetPollFd, reserved) == 12, "HmNetPollFd reserved offset");
    static_assert(offsetof(HmNetPollFd, data) == 16, "HmNetPollFd data offset");
    TestErrnoMapping();
    TestValidation();
    TestConnectRefused();
    TestReadiness();
    TestLoopbackEcho();
    return 0;
}
