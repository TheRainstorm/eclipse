// Command eclipse-tailnet owns one opt-in tsnet node per private Eclipse
// profile. It has no public administration endpoint or general-purpose proxy.
package main

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/gofrs/flock"
	"tailscale.com/client/local"
	"tailscale.com/tsnet"
	"tailscale.com/types/logger"
)

// The system client is queried in a short-lived process. It is never logged
// out by Eclipse, and login is initiated only by an explicit user action.
func main() {
	if len(os.Args) == 2 && (os.Args[1] == "system-status" || os.Args[1] == "system-login") {
		result, err := status(&local.Client{}, strings.TrimPrefix(os.Args[1], "system-"))
		if err != nil || json.NewEncoder(os.Stdout).Encode(result) != nil {
			os.Exit(1)
		}
		return
	}
	if len(os.Args) != 1 || start() != nil {
		os.Exit(1)
	}
}

type config struct {
	Key       string `json:"key"`
	ClientKey string `json:"client_key,omitempty"`
	Directory string `json:"directory"`
	Hostname  string `json:"hostname"`
}

func start() error {
	var cfg config
	if err := json.NewDecoder(io.LimitReader(os.Stdin, 16384)).Decode(&cfg); err != nil {
		return err
	}
	key, err := hex.DecodeString(cfg.Key)
	if err != nil || len(key) != 32 || !filepath.IsAbs(cfg.Directory) || cfg.Hostname == "" {
		return errors.New("invalid profile")
	}
	var clientKey []byte
	if cfg.ClientKey != "" {
		clientKey, err = hex.DecodeString(cfg.ClientKey)
		if err != nil || len(clientKey) != 32 {
			return errors.New("invalid client key")
		}
	}
	lock := flock.New(filepath.Join(cfg.Directory, "node.lock"))
	if ok, err := lock.TryLock(); err != nil || !ok {
		return errors.New("node busy")
	}
	defer lock.Close()
	// Ambient deployment credentials must not register this user profile.
	for _, kv := range os.Environ() {
		k, _, _ := strings.Cut(kv, "=")
		if strings.HasPrefix(strings.ToUpper(k), "TS_") || strings.HasPrefix(strings.ToUpper(k), "TSNET_") {
			os.Unsetenv(k)
		}
	}
	node := &tsnet.Server{Dir: filepath.Join(cfg.Directory, "node"), Hostname: cfg.Hostname, Logf: logger.Discard, UserLogf: logger.Discard}
	if err := node.Start(); err != nil {
		return err
	}
	defer node.Close()
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return err
	}
	defer listener.Close()
	var clientListener net.Listener
	if len(clientKey) == 32 {
		clientListener, err = net.Listen("tcp4", "127.0.0.1:0")
		if err != nil {
			return err
		}
		defer clientListener.Close()
		out := map[string]int{
			"port":        listener.Addr().(*net.TCPAddr).Port,
			"client_port": clientListener.Addr().(*net.TCPAddr).Port,
		}
		if err := json.NewEncoder(os.Stdout).Encode(out); err != nil {
			return err
		}
	} else {
		if err := json.NewEncoder(os.Stdout).Encode(listener.Addr().(*net.TCPAddr).Port); err != nil {
			return err
		}
	}
	b := &bridge{node: node, key: key, clientKey: clientKey}
	return b.run(listener, clientListener)
}

type bridge struct {
	node       *tsnet.Server
	key        []byte
	clientKey  []byte
	mu         sync.Mutex
	pending    map[string]net.Conn
	loginUntil time.Time
}

func (b *bridge) idleWindow() time.Duration {
	b.mu.Lock()
	until := b.loginUntil
	b.mu.Unlock()
	wait := 30 * time.Second
	if remaining := time.Until(until); remaining > wait {
		return remaining
	}
	return wait
}

func (b *bridge) setLoginWindow(until time.Time) {
	b.mu.Lock()
	b.loginUntil = until
	b.mu.Unlock()
}

// Keep the node while the launcher, a listener or a stream owns a connection.
// A crashed caller loses its sockets and cannot leave a shared node running.
func (b *bridge) run(listener, clientListener net.Listener) error {
	var mu sync.Mutex
	owners := 0
	done := false
	closeAll := func() {
		listener.Close()
		if clientListener != nil {
			clientListener.Close()
		}
	}
	idle := time.AfterFunc(30*time.Second, func() {
		mu.Lock()
		defer mu.Unlock()
		if owners == 0 {
			done = true
			closeAll()
		}
	})
	defer idle.Stop()
	limit := make(chan struct{}, 128)
	serve := func(l net.Listener, key []byte, full bool) error {
		for {
			c, err := l.Accept()
			if err != nil {
				if errors.Is(err, net.ErrClosed) {
					return nil
				}
				return err
			}
			select {
			case limit <- struct{}{}:
			default:
				c.Close()
				continue
			}
			go func() {
				defer func() { <-limit; c.Close() }()
				c.SetDeadline(time.Now().Add(4 * time.Second))
				req, err := authenticate(c, key)
				if err != nil {
					return
				}
				mu.Lock()
				if done {
					mu.Unlock()
					return
				}
				owners++
				idle.Stop()
				mu.Unlock()
				defer func() {
					mu.Lock()
					defer mu.Unlock()
					owners--
					if owners == 0 {
						idle.Reset(b.idleWindow())
					}
				}()
				c.SetDeadline(time.Now().Add(10 * time.Second))
				b.handle(c, req, closeAll, full)
			}()
		}
	}
	var wg sync.WaitGroup
	var clientErr error
	if clientListener != nil {
		wg.Add(1)
		go func() {
			defer wg.Done()
			clientErr = serve(clientListener, b.clientKey, false)
		}()
	}
	err := serve(listener, b.key, true)
	closeAll()
	wg.Wait()
	if err != nil {
		return err
	}
	return clientErr
}

type request struct {
	Op     string         `json:"op"`
	Target netip.AddrPort `json:"target,omitempty"`
	Local  netip.Addr     `json:"local,omitempty"`
	Peer   netip.Addr     `json:"peer,omitempty"`
	Port   uint16         `json:"port,omitempty"`
	First  uint16         `json:"first,omitempty"`
	Last   uint16         `json:"last,omitempty"`
	ID     string         `json:"id,omitempty"`
}

func proof(key []byte, side byte, client, server, data []byte) []byte {
	tag := hmac.New(sha256.New, key)
	tag.Write([]byte("eclipse-tailnet-v1"))
	tag.Write([]byte{side})
	tag.Write(client)
	tag.Write(server)
	tag.Write(data)
	return tag.Sum(nil)
}

// A stale endpoint's port can belong to a different process. Authenticate the
// helper before sending even a peer address. The file secret never goes on wire.
func authenticate(c io.ReadWriter, key []byte) (request, error) {
	var req request
	var client, server, mac [32]byte
	if _, err := io.ReadFull(c, client[:]); err != nil {
		return req, err
	}
	rand.Read(server[:])
	if _, err := c.Write(append(server[:], proof(key, 1, client[:], server[:], nil)...)); err != nil {
		return req, err
	}
	if _, err := io.ReadFull(c, mac[:]); err != nil {
		return req, err
	}
	var length uint32
	if err := binary.Read(c, binary.BigEndian, &length); err != nil || length == 0 || length > 4096 {
		return req, errors.New("bad request size")
	}
	data := make([]byte, length)
	if _, err := io.ReadFull(c, data); err != nil {
		return req, err
	}
	if !hmac.Equal(mac[:], proof(key, 2, client[:], server[:], data)) {
		return req, errors.New("caller mismatch")
	}
	d := json.NewDecoder(bytes.NewReader(data))
	d.DisallowUnknownFields()
	err := d.Decode(&req)
	return req, err
}

func send(c io.Writer, data any) error {
	packet, err := json.Marshal(data)
	if err != nil {
		return err
	}
	if len(packet) > 4<<20 {
		return errors.New("oversized reply")
	}
	if err = binary.Write(c, binary.BigEndian, uint32(len(packet))); err != nil {
		return err
	}
	_, err = c.Write(packet)
	return err
}

func reject(c net.Conn, code string) {
	send(c, map[string]string{"error": code})
}
func (b *bridge) handle(c net.Conn, req request, closeAll func(), full bool) {
	if !full && (req.Op == "listen" || req.Op == "take") {
		reject(c, "forbidden")
		return
	}
	if req.Op == "ping" {
		send(c, map[string]bool{"ready": true})
		return
	}
	if req.Op == "take" {
		remote := b.take(req.ID)
		if remote == nil {
			reject(c, "expired")
			return
		}
		relay(c, remote)
		return
	}
	lc, err := b.node.LocalClient()
	if err != nil {
		reject(c, "unavailable")
		return
	}
	if req.Op == "status" || req.Op == "login" || req.Op == "logout" {
		view, err := status(lc, req.Op)
		if err != nil {
			reject(c, "status")
			return
		}
		if req.Op == "login" && view.State != "Running" {
			b.setLoginWindow(time.Now().Add(180 * time.Second))
		} else if view.State == "Running" || req.Op == "logout" {
			b.setLoginWindow(time.Time{})
		}
		send(c, view)
		if req.Op == "logout" {
			// Retire the old node's listeners and UDP leases too. The next
			// account must not inherit sockets or an online status.
			c.Close()
			closeAll()
		}
		return
	}
	view, err := status(lc, "status")
	if err != nil || view.State != "Running" {
		reject(c, "offline")
		return
	}
	known := func(addr netip.Addr) bool {
		return slices.ContainsFunc(view.Peers, func(p peer) bool { return slices.Contains(p.IPs, addr) })
	}
	switch req.Op {
	case "dial":
		if !known(req.Target.Addr()) || req.Target.Port() == 0 {
			reject(c, "unknown_node")
			return
		}
		ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
		defer cancel()
		remote, err := b.node.Dial(ctx, "tcp", req.Target.String())
		if err != nil {
			reject(c, "connect")
			return
		}
		relay(c, remote)
	case "listen":
		if req.Port == 0 {
			reject(c, "port")
			return
		}
		b.listen(c, req.Port)
	case "udp":
		if !known(req.Peer) || !slices.Contains(view.Self.IPs, req.Local) || req.Peer.BitLen() != req.Local.BitLen() ||
			req.First == 0 || req.First > req.Last {
			reject(c, "udp_route")
			return
		}
		b.udp(c, req)
	default:
		reject(c, "invalid_request")
	}
}
