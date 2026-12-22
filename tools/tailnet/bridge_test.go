package main

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"io"
	"net"
	"net/http/httptest"
	"net/netip"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	"tailscale.com/net/netns"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/logger"
)

func check(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

type testNode struct {
	listener net.Listener
	key      []byte
	ip       netip.Addr
}

func testControl(t *testing.T, requireAuth bool) *testcontrol.Server {
	netns.SetEnabled(false)
	t.Cleanup(func() { netns.SetEnabled(true) })
	for _, key := range []string{"TS_AUTHKEY", "TS_AUTH_KEY", "TS_CLIENT_ID", "TS_CLIENT_SECRET", "TS_ID_TOKEN", "TS_AUDIENCE", "TS_CONTROL_URL", "TSNET_FORCE_LOGIN"} {
		t.Setenv(key, "")
	}
	t.Setenv("TS_NO_LOGS_NO_SUPPORT", "true")
	server := &testcontrol.Server{
		RequireAuth:    requireAuth,
		DERPMap:        integration.RunDERPAndSTUN(t, logger.Discard, "127.0.0.1"),
		MagicDNSDomain: "fixture.test", Logf: logger.Discard,
	}
	server.HTTPTestServer = httptest.NewServer(server)
	t.Cleanup(server.HTTPTestServer.Close)
	return server
}

func TestInteractiveLoginAndLogout(t *testing.T) {
	server := testControl(t, true)
	node := &tsnet.Server{Dir: t.TempDir(), Hostname: "signin-fixture", ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
	t.Cleanup(func() { node.Close() })
	lc, err := node.LocalClient()
	check(t, err)
	view, err := status(lc, "login")
	check(t, err)
	if view.URL == "" {
		t.Fatal("no approval link")
	}
	query, err := status(lc, "status")
	check(t, err)
	if query.URL != "" || query.State == "Running" {
		t.Fatal("status exposed pending sign-in")
	}
	if !server.CompleteAuth(view.URL) {
		t.Fatal("test approval not accepted")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	_, err = node.Up(ctx)
	check(t, err)
	view, err = status(lc, "status")
	check(t, err)
	if view.State != "Running" || len(view.Self.IPs) == 0 || view.URL != "" {
		t.Fatal("incomplete sign-in")
	}
	view, err = status(lc, "logout")
	check(t, err)
	if view.State == "Running" || view.URL != "" {
		t.Fatal("node still signed in")
	}
}

func TestColdRestartPersistsLoginAndStatusSettles(t *testing.T) {
	server := testControl(t, true)
	dir := t.TempDir()
	first := &tsnet.Server{Dir: dir, Hostname: "persist-fixture", ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
	lc, err := first.LocalClient()
	check(t, err)
	view, err := status(lc, "login")
	check(t, err)
	if view.URL == "" {
		t.Fatal("no approval link")
	}
	if !server.CompleteAuth(view.URL) {
		t.Fatal("test approval not accepted")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	_, err = first.Up(ctx)
	check(t, err)
	check(t, first.Close())

	// Simulate reopening after the 30s idle exit: Start() alone without Up().
	second := &tsnet.Server{Dir: dir, Hostname: "persist-fixture", ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
	check(t, second.Start())
	lc2, err := second.LocalClient()
	check(t, err)
	view, err = status(lc2, "status")
	check(t, err)
	if view.State != "Running" || len(view.Self.IPs) == 0 {
		t.Fatalf("cold restart status did not settle to Running: state=%q ips=%v", view.State, view.Self.IPs)
	}
	check(t, second.Close())

	// Calling login on a cold-restarting signed-in node must not emit an auth URL.
	third := &tsnet.Server{Dir: dir, Hostname: "persist-fixture", ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
	t.Cleanup(func() { third.Close() })
	check(t, third.Start())
	lc3, err := third.LocalClient()
	check(t, err)
	view, err = status(lc3, "login")
	check(t, err)
	if view.State != "Running" || view.URL != "" {
		t.Fatalf("cold restart login triggered re-auth: state=%q url=%q", view.State, view.URL)
	}
}

func TestIdleWindowExtendsDuringPendingLogin(t *testing.T) {
	b := &bridge{}
	if got := b.idleWindow(); got != 30*time.Second {
		t.Fatalf("default idle window = %v, want 30s", got)
	}
	b.setLoginWindow(time.Now().Add(180 * time.Second))
	if got := b.idleWindow(); got < 170*time.Second {
		t.Fatalf("pending login idle window = %v, want ~180s", got)
	}
	b.setLoginWindow(time.Time{})
	if got := b.idleWindow(); got != 30*time.Second {
		t.Fatalf("cleared idle window = %v, want 30s", got)
	}
}

func TestClientListenerAllowsClientOpsAndRejectsHostOps(t *testing.T) {
	server := testControl(t, false)
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	node := &tsnet.Server{Dir: t.TempDir(), Hostname: "client-scope", ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
	t.Cleanup(func() { node.Close() })
	_, err := node.Up(ctx)
	check(t, err)
	ip, _ := node.TailscaleIPs()
	hostListener, err := net.Listen("tcp4", "127.0.0.1:0")
	check(t, err)
	t.Cleanup(func() { hostListener.Close() })
	clientListener, err := net.Listen("tcp4", "127.0.0.1:0")
	check(t, err)
	t.Cleanup(func() { clientListener.Close() })
	hostKey := make([]byte, 32)
	clientKey := make([]byte, 32)
	rand.Read(hostKey)
	rand.Read(clientKey)
	service := bridge{node: node, key: hostKey, clientKey: clientKey}
	go service.run(hostListener, clientListener)

	client := testNode{clientListener, clientKey, ip}
	var ping struct{ Ready bool }
	client.call(t, request{Op: "ping"}, &ping).Close()
	if !ping.Ready {
		t.Fatal("client ping failed")
	}
	var view snapshot
	client.call(t, request{Op: "status"}, &view).Close()
	if view.State != "Running" || len(view.Self.IPs) == 0 {
		t.Fatalf("client status failed: state=%q", view.State)
	}
	var refusal struct{ Error string }
	client.call(t, request{Op: "listen", Port: 48998}, &refusal).Close()
	if refusal.Error != "forbidden" {
		t.Fatalf("client listen error = %q, want forbidden", refusal.Error)
	}
	refusal.Error = ""
	client.call(t, request{Op: "take", ID: "00000000000000000000000000000000"}, &refusal).Close()
	if refusal.Error != "forbidden" {
		t.Fatalf("client take error = %q, want forbidden", refusal.Error)
	}
}

func testPair(t *testing.T) (testNode, testNode) {
	server := testControl(t, false)
	ctx, cancel := context.WithTimeout(t.Context(), 25*time.Second)
	defer cancel()
	makeNode := func(name string) testNode {
		node := &tsnet.Server{Dir: t.TempDir(), Hostname: name, ControlURL: server.HTTPTestServer.URL, Logf: logger.Discard, UserLogf: logger.Discard}
		t.Cleanup(func() { node.Close() })
		_, err := node.Up(ctx)
		check(t, err)
		ip, _ := node.TailscaleIPs()
		listener, err := net.Listen("tcp4", "127.0.0.1:0")
		check(t, err)
		t.Cleanup(func() { listener.Close() })
		key := make([]byte, 32)
		rand.Read(key)
		service := bridge{node: node, key: key}
		go service.run(listener, nil)
		return testNode{listener, key, ip}
	}
	a, b := makeNode("first"), makeNode("second")
	for _, n := range []testNode{a, b} {
		for {
			var view snapshot
			n.call(t, request{Op: "status"}, &view).Close()
			if len(view.Peers) == 1 && view.Peers[0].ID != "" && view.URL == "" {
				break
			}
			if ctx.Err() != nil {
				t.Fatal("peer directory did not converge")
			}
			time.Sleep(100 * time.Millisecond)
		}
	}
	return a, b
}

func readJSON(t *testing.T, c net.Conn, reply any) {
	t.Helper()
	var n uint32
	check(t, binary.Read(c, binary.BigEndian, &n))
	if n > 4<<20 {
		t.Fatal("oversized reply")
	}
	data := make([]byte, n)
	_, err := io.ReadFull(c, data)
	check(t, err)
	check(t, json.Unmarshal(data, reply))
}

func (n testNode) call(t *testing.T, req request, reply any) net.Conn {
	t.Helper()
	c, err := net.DialTimeout("tcp", n.listener.Addr().String(), time.Second)
	check(t, err)
	t.Cleanup(func() { c.Close() })
	c.SetDeadline(time.Now().Add(12 * time.Second))
	var client [32]byte
	rand.Read(client[:])
	_, err = c.Write(client[:])
	check(t, err)
	var hello [64]byte
	_, err = io.ReadFull(c, hello[:])
	check(t, err)
	if !hmac.Equal(hello[32:], proof(n.key, 1, client[:], hello[:32], nil)) {
		t.Fatal("identity mismatch")
	}
	raw, err := json.Marshal(req)
	check(t, err)
	_, err = c.Write(proof(n.key, 2, client[:], hello[:32], raw))
	check(t, err)
	check(t, send(c, req))
	readJSON(t, c, reply)
	return c
}

func TestBadProofRejected(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	done := make(chan error, 1)
	go func() { _, err := authenticate(server, make([]byte, 32)); done <- err }()
	client.SetDeadline(time.Now().Add(2 * time.Second))
	client.Write(make([]byte, 32))
	_, err := io.ReadFull(client, make([]byte, 64))
	check(t, err)
	client.Write(make([]byte, 32))
	check(t, send(client, request{Op: "status"}))
	if <-done == nil {
		t.Fatal("invalid caller accepted")
	}
}

func TestPrivateTailnet(t *testing.T) {
	host, client := testPair(t)
	const port = 48998
	var listening struct{ Ready bool }
	lease := host.call(t, request{Op: "listen", Port: port}, &listening)
	if !listening.Ready {
		t.Fatal("listen failed")
	}
	var clientSide, serverSide endpoints
	outgoing := client.call(t, request{Op: "dial", Target: netip.AddrPortFrom(host.ip, port)}, &clientSide)
	var incoming struct{ ID string }
	readJSON(t, lease, &incoming)
	accepted := host.call(t, request{Op: "take", ID: incoming.ID}, &serverSide)
	if serverSide.Peer != clientSide.Local || clientSide.Peer != serverSide.Local || clientSide.Local == "" {
		t.Fatal("wrong endpoint")
	}
	var refusal struct{ Error string }
	host.call(t, request{Op: "take", ID: incoming.ID}, &refusal).Close()
	if refusal.Error != "expired" {
		t.Fatal("incoming connection claimed twice")
	}
	_, err := outgoing.Write([]byte("Eclipse"))
	check(t, err)
	p := make([]byte, 7)
	_, err = io.ReadFull(accepted, p)
	check(t, err)
	if string(p) != "Eclipse" {
		t.Fatal("TCP payload changed")
	}
	client.call(t, request{Op: "dial", Target: netip.MustParseAddrPort("127.0.0.1:80")}, &refusal).Close()
	if refusal.Error != "unknown_node" {
		t.Fatal("non-tailnet target accepted")
	}
	socket := func(n testNode, peer netip.Addr, port uint16) net.Conn {
		var result struct{ Local string }
		c := n.call(t, request{Op: "udp", Local: n.ip, Peer: peer, First: port, Last: port}, &result)
		if result.Local != netip.AddrPortFrom(n.ip, port).String() {
			t.Fatal("wrong UDP socket")
		}
		return c
	}
	a := socket(host, client.ip, 49001)
	b := socket(client, host.ip, 49002)
	frame := []byte{0, 5, 0, 0, 1, 2, 3}
	for _, it := range []struct {
		from, to net.Conn
		src, dst uint16
	}{{a, b, 49001, 49002}, {b, a, 49002, 49001}} {
		binary.BigEndian.PutUint16(frame[2:], it.dst)
		_, err := it.from.Write(frame)
		check(t, err)
		var received [7]byte
		_, err = io.ReadFull(it.to, received[:])
		check(t, err)
		if binary.BigEndian.Uint16(received[2:]) != it.src || string(received[4:]) != string(frame[4:]) {
			t.Fatal("datagram changed")
		}
	}
}

// Optional cross-language integration: only newly created fixture nodes and
// new profiles are passed to the explicit local Rust test binary.
func TestEclipseStream(t *testing.T) {
	testBin := os.Getenv("ECLIPSE_TAILNET_TEST_BIN")
	if testBin == "" {
		t.Skip("set ECLIPSE_TAILNET_TEST_BIN to the uu-core test binary")
	}
	a, b := testPair(t)
	root := t.TempDir()
	for name, n := range map[string]testNode{"host": a, "viewer": b} {
		dir := filepath.Join(root, name, "tailscale")
		check(t, os.MkdirAll(dir, 0700))
		payload, err := json.Marshal(map[string]any{"key": hex.EncodeToString(n.key), "port": n.listener.Addr().(*net.TCPAddr).Port})
		check(t, err)
		check(t, os.WriteFile(filepath.Join(dir, "endpoint.json"), payload, 0600))
	}
	cmd := exec.CommandContext(t.Context(), testBin, "--exact", "tailscale::tests::encrypted_stream_on_private_tailnet", "--ignored", "--test-threads=1")
	cmd.Env = append(os.Environ(), "ECLIPSE_TEST_TAILNET="+root, "ECLIPSE_PROFILE_DIR="+filepath.Join(root, "profile"), "XDG_DOWNLOAD_DIR="+filepath.Join(root, "downloads"))
	data, err := cmd.CombinedOutput()
	t.Log(string(data))
	check(t, err)
	if !bytes.Contains(data, []byte("1 passed")) {
		t.Fatal("the Rust integration test was not executed")
	}
}
