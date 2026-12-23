package main

import (
	"bufio"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"io"
	randv2 "math/rand/v2"
	"net"
	"net/netip"
	"strconv"
	"time"

	"tailscale.com/net/tsaddr"
)

type endpoints struct {
	Local string `json:"local"`
	Peer  string `json:"peer"`
}

// Only TCP ports on this tsnet node are published. Incoming TLS is handed
// through unmodified. A pending stream can be claimed once by an authenticated
// caller, with no protocol bytes consumed from the remote endpoint.
func (b *bridge) listen(control net.Conn, port uint16) {
	listener, err := b.node.Listen("tcp", ":"+strconv.Itoa(int(port)))
	if err != nil {
		reject(control, "listen")
		return
	}
	defer listener.Close()
	if send(control, map[string]bool{"ready": true}) != nil {
		return
	}
	control.SetDeadline(time.Time{})
	go func() {
		var byte [1]byte
		control.Read(byte[:])
		listener.Close()
	}()
	for {
		stream, err := listener.Accept()
		if err != nil {
			return
		}
		var nonce [16]byte
		rand.Read(nonce[:])
		id := hex.EncodeToString(nonce[:])
		b.mu.Lock()
		if len(b.pending) >= 16 {
			b.mu.Unlock()
			stream.Close()
			continue
		}
		if b.pending == nil {
			b.pending = make(map[string]net.Conn)
		}
		b.pending[id] = stream
		b.mu.Unlock()
		time.AfterFunc(5*time.Second, func() {
			if c := b.take(id); c != nil {
				c.Close()
			}
		})
		control.SetWriteDeadline(time.Now().Add(3 * time.Second))
		if send(control, map[string]string{"id": id}) != nil {
			return
		}
	}
}

func (b *bridge) take(id string) net.Conn {
	b.mu.Lock()
	defer b.mu.Unlock()
	remote := b.pending[id]
	delete(b.pending, id)
	return remote
}

func relay(c, remote net.Conn) {
	defer remote.Close()
	local, err := netip.ParseAddrPort(remote.LocalAddr().String())
	if err != nil || !tsaddr.IsTailscaleIP(local.Addr()) {
		reject(c, "local")
		return
	}
	peer, err := netip.ParseAddrPort(remote.RemoteAddr().String())
	if err != nil || !tsaddr.IsTailscaleIP(peer.Addr()) || local.Addr().BitLen() != peer.Addr().BitLen() {
		reject(c, "peer")
		return
	}
	if send(c, endpoints{local.String(), peer.String()}) != nil {
		return
	}
	c.SetDeadline(time.Time{})
	go func() { io.Copy(c, remote); c.Close() }()
	io.Copy(remote, c)
}

// Each UDP binding owns one authenticated local connection. A length and port
// preserve datagram boundaries, while the address is fixed to the signaling
// peer. The remote leg stays UDP on the tailnet, including the DTLS handshake.
func (b *bridge) udp(c net.Conn, req request) {
	count := int(req.Last) - int(req.First) + 1
	start := randv2.IntN(count)
	var socket net.PacketConn
	var local netip.AddrPort
	for i := 0; i < count; i++ {
		port := req.First + uint16((i+start)%count)
		local = netip.AddrPortFrom(req.Local, port)
		pc, err := b.node.ListenPacket("udp", local.String())
		if err == nil {
			socket = pc
			break
		}
	}
	if socket == nil {
		reject(c, "ports")
		return
	}
	defer socket.Close()
	if send(c, map[string]string{"local": local.String()}) != nil {
		return
	}
	c.SetDeadline(time.Time{})
	if tc, ok := c.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
		_ = tc.SetReadBuffer(1 << 20)
		_ = tc.SetWriteBuffer(1 << 20)
	}
	go udpInbound(c, socket, req.Peer)
	reader := bufio.NewReaderSize(c, 256*1024)
	frame := make([]byte, 65536)
	peer := &net.UDPAddr{IP: req.Peer.AsSlice()}
	for {
		if _, err := io.ReadFull(reader, frame[:4]); err != nil {
			return
		}
		n := int(binary.BigEndian.Uint16(frame)) - 2
		port := binary.BigEndian.Uint16(frame[2:])
		if n <= 0 || n > 65507 || port == 0 {
			return
		}
		if _, err := io.ReadFull(reader, frame[:n]); err != nil {
			return
		}
		peer.Port = int(port)
		if _, err := socket.WriteTo(frame[:n], peer); err != nil {
			return
		}
	}
}

func udpInbound(c net.Conn, socket net.PacketConn, peer netip.Addr) {
	defer c.Close()
	frame := make([]byte, 65536)
	for {
		n, addr, err := socket.ReadFrom(frame[4:])
		if err != nil {
			return
		}
		sender, ok := addr.(*net.UDPAddr)
		if !ok || n <= 0 || n > 65507 || sender.AddrPort().Addr().Unmap() != peer {
			continue
		}
		binary.BigEndian.PutUint16(frame, uint16(n+2))
		binary.BigEndian.PutUint16(frame[2:], sender.AddrPort().Port())
		if _, err := c.Write(frame[:4+n]); err != nil {
			return
		}
	}
}
