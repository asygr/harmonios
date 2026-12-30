#include "guest_network.h"

#include "darwin_errno.h"

#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>
#include <atomic>

namespace {
constexpr uint32_t kDarwinAfInet = 2;
constexpr uint32_t kDarwinAfInet6 = 30;
constexpr uint32_t kDarwinSockStream = 1;
constexpr uint32_t kDarwinSockDgram = 2;
constexpr uint32_t kDarwinIpprotoIcmp = 1;
constexpr uint32_t kDarwinIpprotoTcp = 6;
constexpr uint32_t kDarwinIpprotoUdp = 17;
constexpr uint32_t kDarwinIpprotoIcmpv6 = 58;
constexpr uint32_t kDarwinMsgOob = 0x1;
constexpr uint32_t kDarwinMsgPeek = 0x2;
constexpr uint32_t kDarwinMsgDontroute = 0x4;
constexpr uint32_t kDarwinMsgWaitall = 0x40;
constexpr uint32_t kDarwinMsgDontwait = 0x80;
constexpr uint32_t kDarwinMsgNosignal = 0x80000;
constexpr uint32_t kDarwinMsgMask = kDarwinMsgOob | kDarwinMsgPeek |
    kDarwinMsgDontroute | kDarwinMsgWaitall | kDarwinMsgDontwait |
    kDarwinMsgNosignal;
constexpr uint32_t kDarwinONonblock = 0x4;
constexpr uint32_t kDarwinFGetfl = 3;
constexpr uint32_t kDarwinFSetfl = 4;
constexpr uint32_t kDarwinPollIn = 0x01;
constexpr uint32_t kDarwinPollPri = 0x02;
constexpr uint32_t kDarwinPollOut = 0x04;
constexpr uint32_t kDarwinPollErr = 0x08;
constexpr uint32_t kDarwinPollHup = 0x10;
constexpr uint32_t kDarwinPollNval = 0x20;
constexpr uint32_t kDarwinPollInputMask = kDarwinPollIn |
    kDarwinPollPri | kDarwinPollOut;
constexpr size_t kMaxPollDescriptors = 64;

int HostNoSignalFlag()
{
#ifdef MSG_NOSIGNAL
    return MSG_NOSIGNAL;
#else
    // Socket creation installs SO_NOSIGPIPE where that is the host API.
    return 0;
#endif
}

bool TranslateMessageFlags(uint32_t guest, int &host)
{
    if (guest & ~kDarwinMsgMask) return false;
    host = 0;
    if (guest & kDarwinMsgOob) host |= MSG_OOB;
    if (guest & kDarwinMsgPeek) host |= MSG_PEEK;
    if (guest & kDarwinMsgDontroute) host |= MSG_DONTROUTE;
    if (guest & kDarwinMsgWaitall) host |= MSG_WAITALL;
    if (guest & kDarwinMsgDontwait) host |= MSG_DONTWAIT;
    if (guest & kDarwinMsgNosignal) host |= HostNoSignalFlag();
    return true;
}

uint32_t ToHostIpv4(const HmNetAddress *guest, sockaddr_in &host)
{
    if (!guest) return 14;
    if (guest->family != kDarwinAfInet) return 47;
    // IPv4 has no scope identifier. The remaining address bytes are reserved
    // and are not part of the 32-bit IPv4 address.
    if (guest->scope_id != 0) return 22;
    host = {};
    host.sin_family = AF_INET;
    host.sin_port = htons(guest->port); // Guest port is host byte order.
    // Do not reinterpret HmNetAddress as sockaddr: its address bytes already
    // have network order, while sin_family/sin_port have host-specific layouts.
    std::memcpy(&host.sin_addr, guest->address, sizeof(host.sin_addr));
    return 0;
}

uint32_t ToHostIpv6(const HmNetAddress *guest, sockaddr_in6 &host)
{
    if (!guest) return 14;
    if (guest->family != kDarwinAfInet6) return 47;
    host = {};
#if defined(__APPLE__)
    host.sin6_len = sizeof(host);
#endif
    host.sin6_family = AF_INET6;
    host.sin6_port = htons(guest->port);
    std::memcpy(&host.sin6_addr, guest->address, sizeof(host.sin6_addr));
    host.sin6_scope_id = guest->scope_id;
    return 0;
}

uint32_t FromHostIpv4(const sockaddr_in &host, HmNetAddress *guest)
{
    if (!guest) return 14;
    if (host.sin_family != AF_INET) return 47;
    HmNetAddress converted {};
    converted.family = kDarwinAfInet;
    std::memcpy(converted.address, &host.sin_addr, sizeof(host.sin_addr));
    converted.port = ntohs(host.sin_port); // Guest port is host byte order.
    converted.scope_id = 0;
    *guest = converted;
    return 0;
}

bool IsHostIpAddress(const sockaddr_storage &host, socklen_t length)
{
    return (host.ss_family == AF_INET && length >= sizeof(sockaddr_in)) ||
        (host.ss_family == AF_INET6 && length >= sizeof(sockaddr_in6));
}

uint32_t FromHostIpAddress(const sockaddr_storage &host, socklen_t length, HmNetAddress *guest)
{
    if (!guest) return 14;
    if (!IsHostIpAddress(host, length)) return 47;
    if (host.ss_family == AF_INET) {
        sockaddr_in ipv4 {};
        std::memcpy(&ipv4, &host, sizeof(ipv4));
        return FromHostIpv4(ipv4, guest);
    }
    sockaddr_in6 ipv6 {};
    std::memcpy(&ipv6, &host, sizeof(ipv6));
    HmNetAddress converted {};
    converted.family = kDarwinAfInet6;
    std::memcpy(converted.address, &ipv6.sin6_addr, sizeof(ipv6.sin6_addr));
    converted.port = ntohs(ipv6.sin6_port);
    converted.scope_id = ipv6.sin6_scope_id;
    *guest = converted;
    return 0;
}
}

// How many sockets the guest asked for, and how many were refused. If the count
// stays zero the request never reached this layer, which points at resolution or
// an earlier stage rather than at connect.
static std::atomic<unsigned> hm_net_socket_calls {0};
static std::atomic<unsigned> hm_net_connect_calls {0};

unsigned hm_net_socket_call_count() { return hm_net_socket_calls.load(std::memory_order_relaxed); }
unsigned hm_net_connect_call_count() { return hm_net_connect_calls.load(std::memory_order_relaxed); }

extern "C" uint32_t hm_guest_net_socket_create(const void *, uint32_t domain,
    uint32_t type, uint32_t protocol, int32_t *descriptor)
{
    if (!descriptor) return 14;
    *descriptor = -1;
    if (domain != kDarwinAfInet && domain != kDarwinAfInet6) return 47;
    // TODO(NET-1): support Darwin SOCK_NONBLOCK/SOCK_CLOEXEC only after their
    // target-iOS XNU definitions are audited. NET-1 currently accepts exactly
    // SOCK_STREAM and rejects every type flag instead of guessing their values.
    hm_net_socket_calls.fetch_add(1, std::memory_order_relaxed);
    int hostType = 0;
    int hostProto = 0;
    if (type == kDarwinSockStream) {
        if (protocol != 0 && protocol != kDarwinIpprotoTcp) return 43;
        hostType = SOCK_STREAM;
        hostProto = protocol == kDarwinIpprotoTcp ? IPPROTO_TCP : 0;
    } else if (type == kDarwinSockDgram) {
        hostType = SOCK_DGRAM;
        if (protocol == 0) hostProto = 0;
        else if (protocol == kDarwinIpprotoUdp) hostProto = IPPROTO_UDP;
        else if (protocol == kDarwinIpprotoIcmp && domain == kDarwinAfInet) hostProto = IPPROTO_ICMP;
        else if (protocol == kDarwinIpprotoIcmpv6 && domain == kDarwinAfInet6) hostProto = IPPROTO_ICMPV6;
        else return 43;
    } else {
        return 41;
    }
    const int hostDomain = domain == kDarwinAfInet6 ? AF_INET6 : AF_INET;
    const int fd = socket(hostDomain, hostType, hostProto);
    if (fd < 0) return HmDarwinError(errno);
#if defined(IPV6_V6ONLY)
    if (hostDomain == AF_INET6) {
        // Default to V6ONLY so dual-socket servers (e.g. GCDWebServer binding
        // 0.0.0.0:port and [::]:port separately) never collide with EADDRINUSE
        // on Linux/OHOS. Explicit setsockopt(IPV6_V6ONLY, 0) can still override.
        const int v6only = 1;
        (void)setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &v6only, sizeof(v6only));
    }
#endif
#if !defined(MSG_NOSIGNAL) && defined(SO_NOSIGPIPE)
    const int enabled = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled, sizeof(enabled)) != 0) {
        const int error = errno;
        close(fd);
        return HmDarwinError(error);
    }
#endif
    *descriptor = fd;
    return 0;
}

extern "C" uint32_t hm_guest_net_connect(const void *, int32_t descriptor,
    const HmNetAddress *address)
{
    hm_net_connect_calls.fetch_add(1, std::memory_order_relaxed);
    if (!address) return 14;
    if (address->family == kDarwinAfInet6) {
        sockaddr_in6 host6 {};
        const uint32_t error = ToHostIpv6(address, host6);
        if (error) return error;
        return connect(descriptor, reinterpret_cast<const sockaddr *>(&host6),
            sizeof(host6)) == 0 ? 0 : HmDarwinError(errno);
    }
    sockaddr_in host {};
    const uint32_t error = ToHostIpv4(address, host);
    if (error) return error;
    // A single libc call preserves EINTR, EAGAIN and EINPROGRESS for the Rust
    // guest. Retrying here would change observable nonblocking socket semantics.
    return connect(descriptor, reinterpret_cast<const sockaddr *>(&host),
        sizeof(host)) == 0 ? 0 : HmDarwinError(errno);
}

extern "C" uint32_t hm_guest_net_send(const void *, int32_t descriptor,
    const uint8_t *data, size_t size, uint32_t flags,
    const HmNetAddress *destination, size_t *count)
{
    if (!count || (!data && size)) return 14;
    *count = 0;
    int hostFlags = 0;
    if (!TranslateMessageFlags(flags, hostFlags)) return 22;
    // Never let a guest write terminate the host process with SIGPIPE.
    // TODO(NET-2): deliver guest SIGPIPE semantics in the runtime instead.
    hostFlags |= HostNoSignalFlag();
    ssize_t sent = 0;
    if (destination && destination->family == kDarwinAfInet6) {
        sockaddr_in6 host {};
        const uint32_t error = ToHostIpv6(destination, host);
        if (error) return error;
        sent = sendto(descriptor, data, size, hostFlags,
            reinterpret_cast<const sockaddr *>(&host), sizeof(host));
    } else if (destination) {
        sockaddr_in host {};
        const uint32_t error = ToHostIpv4(destination, host);
        if (error) return error;
        sent = sendto(descriptor, data, size, hostFlags,
            reinterpret_cast<const sockaddr *>(&host), sizeof(host));
    } else {
        sent = send(descriptor, data, size, hostFlags);
    }
    if (sent < 0) return HmDarwinError(errno);
    *count = static_cast<size_t>(sent);
    return 0;
}

extern "C" uint32_t hm_guest_net_receive(const void *, int32_t descriptor,
    uint8_t *output, size_t size, uint32_t flags, HmNetAddress *from,
    size_t *count)
{
    if (!count || (!output && size)) return 14;
    *count = 0;
    int hostFlags = 0;
    if (!TranslateMessageFlags(flags, hostFlags)) return 22;
    ssize_t received = 0;
    sockaddr_storage hostFrom {};
    sockaddr_storage connectedPeer {};
    socklen_t peerLength = sizeof(connectedPeer);
    int peerError = 0;
    bool haveConnectedPeer = false;
    if (from) {
        // Capture a connected TCP peer before I/O. macOS may leave recvfrom's
        // source empty, and querying only after the echo peer closes can race
        // with socket teardown. No guest address bytes are invented here.
        if (getpeername(descriptor, reinterpret_cast<sockaddr *>(&connectedPeer),
            &peerLength) == 0) {
            haveConnectedPeer = true;
        } else {
            peerError = errno; // Unconnected datagram sockets can use recvfrom.
        }
    }
    socklen_t fromLength = sizeof(hostFrom);
    if (from) {
        received = recvfrom(descriptor, output, size, hostFlags,
            reinterpret_cast<sockaddr *>(&hostFrom), &fromLength);
    } else {
        received = recv(descriptor, output, size, hostFlags);
    }
    if (received < 0) return HmDarwinError(errno);
    if (from) {
        if (!IsHostIpAddress(hostFrom, fromLength) && haveConnectedPeer) {
            hostFrom = connectedPeer;
            fromLength = peerLength;
        } else if (fromLength == 0 && peerError) {
            return HmDarwinError(peerError);
        }
        const uint32_t error = FromHostIpAddress(hostFrom, fromLength, from);
        if (error) return error;
    }
    *count = static_cast<size_t>(received);
    return 0;
}

extern "C" uint32_t hm_guest_net_shutdown(const void *, int32_t descriptor,
    uint32_t how)
{
    if (how > 2) return 22; // Darwin SHUT_RD/SHUT_WR/SHUT_RDWR are 0/1/2.
    return shutdown(descriptor, static_cast<int>(how)) == 0 ? 0 : HmDarwinError(errno);
}

extern "C" uint32_t hm_guest_net_fcntl(const void *, int32_t descriptor,
    uint32_t command, uint64_t argument, uint64_t *result)
{
    if (!result) return 14;
    *result = 0;
    if (command == kDarwinFGetfl) {
        const int flags = fcntl(descriptor, F_GETFL);
        if (flags < 0) return HmDarwinError(errno);
        // Host access-mode and platform-specific flags are intentionally not
        // exposed as Darwin bits. NET-1 exposes only Darwin O_NONBLOCK (0x4).
        *result = (flags & O_NONBLOCK) ? kDarwinONonblock : 0;
        return 0;
    }
    if (command == kDarwinFSetfl) {
        const int current = fcntl(descriptor, F_GETFL);
        if (current < 0) return HmDarwinError(errno);
        // Preserve unrelated host flags, but translate only guest O_NONBLOCK.
        const int updated = (current & ~O_NONBLOCK) |
            ((argument & kDarwinONonblock) ? O_NONBLOCK : 0);
        if (fcntl(descriptor, F_SETFL, updated) < 0) return HmDarwinError(errno);
        return 0;
    }
    return 22;
}

extern "C" uint32_t hm_guest_net_socket_error(const void *, int32_t descriptor,
    int32_t *value)
{
    if (!value) return 14;
    *value = 0;
    int pending = 0;
    socklen_t length = sizeof(pending);
    if (getsockopt(descriptor, SOL_SOCKET, SO_ERROR, &pending, &length) != 0) {
        return HmDarwinError(errno);
    }
    if (length != sizeof(pending)) return 5;
    // getsockopt succeeded even when the pending socket error is nonzero.
    // SO_ERROR is read-and-clear on both Darwin and the supported host APIs.
    *value = static_cast<int32_t>(HmDarwinError(pending));
    return 0;
}

extern "C" uint32_t hm_guest_net_poll(const void *, HmNetPollFd *items,
    size_t count, int32_t timeout, uint32_t *ready_count)
{
    if (!ready_count) return 14;
    *ready_count = 0;
    if ((!items && count) || timeout < -1) return !items && count ? 14 : 22;
    if (count > kMaxPollDescriptors) return 45;

    pollfd host[kMaxPollDescriptors] {};
    for (size_t index = 0; index < count; ++index) {
        items[index].revents = 0;
        items[index].reserved = 0;
        items[index].data = 0;
        host[index].fd = items[index].descriptor;
        if (items[index].descriptor < 0) continue;
        if (items[index].events & ~kDarwinPollInputMask) return 22;
        short events = 0;
        if (items[index].events & kDarwinPollIn) events |= POLLIN;
        if (items[index].events & kDarwinPollPri) events |= POLLPRI;
        if (items[index].events & kDarwinPollOut) events |= POLLOUT;
        host[index].events = events;
    }

    const int polled = poll(host, count, timeout);
    if (polled < 0) return HmDarwinError(errno);

    uint32_t ready = 0;
    for (size_t index = 0; index < count; ++index) {
        uint32_t revents = 0;
        if (host[index].revents & POLLIN) revents |= kDarwinPollIn;
        if (host[index].revents & POLLPRI) revents |= kDarwinPollPri;
        if (host[index].revents & POLLOUT) revents |= kDarwinPollOut;
        if (host[index].revents & POLLERR) revents |= kDarwinPollErr;
        if (host[index].revents & POLLHUP) revents |= kDarwinPollHup;
        if (host[index].revents & POLLNVAL) revents |= kDarwinPollNval;
        items[index].revents = revents;
        if (revents) ++ready;

        // Socket kqueue READ reports bytes available without consuming them.
        // Include EOF/error wakeups so an empty read-side returns data=0.
        if ((items[index].events & kDarwinPollIn) &&
            (revents & (kDarwinPollIn | kDarwinPollErr | kDarwinPollHup))) {
            int available = 0;
            if (ioctl(items[index].descriptor, FIONREAD, &available) != 0) {
                available = (revents & kDarwinPollIn) ? 1 : 0;
            }
            items[index].data = available;
        } else if ((items[index].events & kDarwinPollOut) &&
            (revents & kDarwinPollOut)) {
            int sndbuf = 0;
            socklen_t sndlen = sizeof(sndbuf);
            if (getsockopt(items[index].descriptor, SOL_SOCKET, SO_SNDBUF,
                    &sndbuf, &sndlen) == 0 && sndbuf > 0) {
                items[index].data = sndbuf;
            } else {
                items[index].data = 65536;
            }
        }
    }
    *ready_count = ready;
    return 0;
}
