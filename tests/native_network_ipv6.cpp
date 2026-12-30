#include "guest_network.h"
#include <arpa/inet.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#include <array>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <string>

namespace {
void Check(bool good, const std::string &message)
{
    if (!good) {
        std::cerr << message << '\n';
        std::exit(1);
    }
}
class Fd {
public:
    explicit Fd(int value) : value_(value) {
        Check(value_ >= 0, "create loopback socket");
        const timeval timeout {2, 0};
        Check(setsockopt(value_, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0 &&
            setsockopt(value_, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) == 0,
            "set loopback socket timeout");
    }
    ~Fd() { close(value_); }
    Fd(const Fd &) = delete;
    Fd &operator=(const Fd &) = delete;
    int get() const { return value_; }
private:
    int value_;
};
int GuestSocket(uint32_t family, uint32_t kind)
{
    int32_t descriptor = -1;
    Check(hm_guest_net_socket_create(nullptr, family, kind, 0, &descriptor) == 0, "guest socket create");
    return descriptor;
}
sockaddr_in6 Bind6(int fd)
{
    sockaddr_in6 addr {};
#ifdef __APPLE__
    addr.sin6_len = sizeof(addr);
#endif
    addr.sin6_family = AF_INET6;
    addr.sin6_addr = in6addr_loopback;
    Check(bind(fd, reinterpret_cast<const sockaddr *>(&addr), sizeof(addr)) == 0, "bind ::1 only");
    socklen_t len = sizeof(addr);
    Check(getsockname(fd, reinterpret_cast<sockaddr *>(&addr), &len) == 0 && len == sizeof(addr),
        "getsockname ::1");
    return addr;
}
sockaddr_in Bind4(int fd)
{
    sockaddr_in addr {};
#ifdef __APPLE__
    addr.sin_len = sizeof(addr);
#endif
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    Check(bind(fd, reinterpret_cast<const sockaddr *>(&addr), sizeof(addr)) == 0, "bind 127.0.0.1 only");
    socklen_t len = sizeof(addr);
    Check(getsockname(fd, reinterpret_cast<sockaddr *>(&addr), &len) == 0 && len == sizeof(addr),
        "getsockname 127.0.0.1");
    return addr;
}
HmNetAddress Guest6(const sockaddr_in6 &addr)
{
    HmNetAddress out {};
    out.family = 30;
    out.port = ntohs(addr.sin6_port);
    out.scope_id = addr.sin6_scope_id;
    std::memcpy(out.address, &addr.sin6_addr, 16);
    return out;
}
HmNetAddress Guest4(const sockaddr_in &addr)
{
    HmNetAddress out {};
    out.family = 2;
    out.port = ntohs(addr.sin_port);
    std::memcpy(out.address, &addr.sin_addr, 4);
    return out;
}
void Same(const HmNetAddress &found, const HmNetAddress &expected)
{
    Check(found.family == expected.family && found.port == expected.port &&
        found.scope_id == expected.scope_id && std::memcmp(found.address, expected.address, 16) == 0,
        "guest source family/address/port/scope did not match exact loopback peer");
}
constexpr std::array<uint8_t,8> payload {{0x23,0x72,0x51,0x06,0x90,0x42,0x00,0xed}};

void Send6()
{
    Fd receiver(socket(AF_INET6, SOCK_DGRAM, 0));
    Fd sender(GuestSocket(30, 2));
    const auto local = Bind6(receiver.get());
    const auto source = Bind6(sender.get());
    const auto destination = Guest6(local);
    size_t count = 99;
    const auto error = hm_guest_net_send(nullptr,sender.get(),payload.data(),payload.size(),0,&destination,&count);
    Check(error == 0 && count == payload.size(), "IPv6 explicit UDP sendto errno=" + std::to_string(error));
    std::array<uint8_t,8> bytes {};
    sockaddr_in6 from {};
    socklen_t len=sizeof(from);
    const auto n = recvfrom(receiver.get(),bytes.data(),bytes.size(),0,reinterpret_cast<sockaddr *>(&from),&len);
    Check(n == static_cast<ssize_t>(payload.size()) && bytes == payload && len == sizeof(from)
        && from.sin6_port == source.sin6_port && IN6_IS_ADDR_LOOPBACK(&from.sin6_addr), "IPv6 exact UDP delivered");
    std::cout << "IPv6 explicit sendto PASS\n";
}
void Receive6()
{
    Fd sender(socket(AF_INET6, SOCK_DGRAM, 0));
    Fd receiver(GuestSocket(30, 2));
    const auto local = Bind6(receiver.get());
    const auto source = Bind6(sender.get());
    Check(sendto(sender.get(),payload.data(),payload.size(),0,reinterpret_cast<const sockaddr *>(&local),sizeof(local))
        == static_cast<ssize_t>(payload.size()), "real UDP6 input");
    std::array<uint8_t,8> bytes {};
    HmNetAddress from {};
    size_t count = 99;
    const auto error = hm_guest_net_receive(nullptr,receiver.get(),bytes.data(),bytes.size(),0,&from,&count);
    Check(error == 0 && count == payload.size(), "IPv6 recvfrom errno=" + std::to_string(error));
    Check(payload == bytes, "IPv6 recvfrom exact payload");
    Same(from,Guest6(source));
    // A zero-length datagram is successful and still carries source metadata.
    Check(sendto(sender.get(),payload.data(),0,0,reinterpret_cast<const sockaddr *>(&local),sizeof(local)) == 0,
        "real empty UDP6 input");
    Check(hm_guest_net_receive(nullptr,receiver.get(),bytes.data(),bytes.size(),0,&from,&count) == 0 && count == 0,
        "IPv6 empty datagram");
    Same(from,Guest6(source));
    // Nonblocking empty queue needs Darwin EAGAIN and no progress.
    count = 99;
    Check(hm_guest_net_receive(nullptr,receiver.get(),bytes.data(),bytes.size(),0x80,&from,&count) == 35
        && count == 0, "IPv6 empty nonblocking queue");
    std::cout << "IPv6 recvfrom / empty datagram / EAGAIN PASS\n";
}
void Tcp6()
{
    Fd listener(socket(AF_INET6, SOCK_STREAM, 0));
    const auto local = Bind6(listener.get());
    Check(listen(listener.get(),1) == 0, "listen ::1");
    Fd client(GuestSocket(30, 1));
    const auto destination=Guest6(local);
    Check(hm_guest_net_connect(nullptr,client.get(),&destination) == 0, "connect ::1");
    Fd peer(accept(listener.get(),nullptr,nullptr));
    Check(send(peer.get(),payload.data(),1,0) == 1, "TCP6 input byte");
    uint8_t byte=0;
    HmNetAddress from {};
    size_t count=99;
    const auto error=hm_guest_net_receive(nullptr,client.get(),&byte,1,0,&from,&count);
    Check(error == 0 && count == 1 && byte == payload[0],"IPv6 connected recvfrom errno="+std::to_string(error));
    Same(from,destination);
    std::cout << "IPv6 connected peer recvfrom PASS\n";
}
void Udp4()
{
    Fd receiver(GuestSocket(2, 2));
    Fd sender(GuestSocket(2, 2));
    const auto local = Bind4(receiver.get());
    const auto source = Bind4(sender.get());
    const auto destination = Guest4(local);
    size_t count = 99;
    Check(hm_guest_net_send(nullptr,sender.get(),payload.data(),payload.size(),0,&destination,&count) == 0
        && count == payload.size(), "IPv4 explicit UDP send");
    std::array<uint8_t,8> bytes {};
    HmNetAddress from {};
    Check(hm_guest_net_receive(nullptr,receiver.get(),bytes.data(),bytes.size(),0,&from,&count) == 0
        && count == payload.size() && bytes == payload, "IPv4 UDP receive");
    Same(from,Guest4(source));
    auto invalid=destination;
    invalid.scope_id=1;
    count=99;
    Check(hm_guest_net_send(nullptr,sender.get(),payload.data(),1,0,&invalid,&count) == 22 && count == 0,
        "IPv4 scope rejected without send progress");
    invalid.family=99;
    Check(hm_guest_net_send(nullptr,sender.get(),payload.data(),1,0,&invalid,&count) == 47 && count == 0,
        "unknown destination family rejected without send progress");
    std::cout << "IPv4 UDP / invalid scope and family PASS\n";
}
}
int main(int argc,char **argv)
{
    const std::string selected=argc > 1 ? argv[1] : "all";
    Check(selected == "send" || selected == "receive" || selected == "tcp" ||
        selected == "v4" || selected == "all", "unknown loopback scenario");
    if(selected == "send" || selected == "all") Send6();
    if(selected == "receive" || selected == "all") Receive6();
    if(selected == "tcp" || selected == "all") Tcp6();
    if(selected == "v4" || selected == "all") Udp4();
}
