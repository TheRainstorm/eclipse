// Eclipse only needs the local node and its Tailnet peers. In particular,
// addresses of physical endpoints, accounts and public keys never enter the UI.
package main

import (
	"context"
	"errors"
	"net/netip"
	"sort"
	"strings"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/net/tsaddr"
)

type peer struct {
	ID     string       `json:"id"`
	Name   string       `json:"name"`
	DNS    string       `json:"dns"`
	IPs    []netip.Addr `json:"ips"`
	Online bool         `json:"online"`
}

type snapshot struct {
	State string `json:"state"`
	URL   string `json:"url,omitempty"`
	Self  peer   `json:"self"`
	Peers []peer `json:"peers"`
}

func card(p *ipnstate.PeerStatus) peer {
	result := peer{IPs: []netip.Addr{}}
	if p == nil {
		return result
	}
	result.ID = string(p.ID)
	result.Name = p.HostName
	result.DNS = strings.TrimSuffix(p.DNSName, ".")
	result.Online = p.Online
	for _, ip := range p.TailscaleIPs {
		if tsaddr.IsTailscaleIP(ip) && !ip.Is4In6() && ip.Zone() == "" {
			result.IPs = append(result.IPs, ip)
		}
	}
	return result
}

func starting(info *ipnstate.Status) bool {
	return info.BackendState == "NoState" || info.BackendState == "Starting" ||
		(info.BackendState == "Running" && (info.Self == nil || len(info.Self.TailscaleIPs) == 0))
}

func status(lc *local.Client, op string) (*snapshot, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	info, err := lc.Status(ctx)
	if err != nil {
		return nil, err
	}
	if op == "status" || op == "login" {
		for i := 0; i < 30 && starting(info); i++ {
			time.Sleep(100 * time.Millisecond)
			info, err = lc.Status(ctx)
			if err != nil {
				return nil, err
			}
		}
	}
	switch op {
	case "login":
		switch info.BackendState {
		case "Stopped":
			_, err = lc.EditPrefs(ctx, &ipn.MaskedPrefs{Prefs: ipn.Prefs{WantRunning: true}, WantRunningSet: true})
		case "NeedsLogin", "NoState":
			if info.AuthURL == "" {
				err = lc.StartLoginInteractive(ctx)
			}
		}
		if err != nil {
			return nil, err
		}
		for i := 0; i < 30 && info.AuthURL == "" && info.BackendState != "Running" && info.BackendState != "NeedsMachineAuth"; i++ {
			time.Sleep(100 * time.Millisecond)
			info, err = lc.Status(ctx)
			if err != nil {
				return nil, err
			}
		}
	case "logout":
		if err = lc.Logout(ctx); err != nil {
			return nil, err
		}
		info, err = lc.Status(ctx)
		if err != nil {
			return nil, err
		}
	case "status":
	default:
		return nil, errors.New("invalid operation")
	}
	view := &snapshot{State: info.BackendState, Self: card(info.Self), Peers: []peer{}}
	if op == "login" && info.BackendState != "Running" {
		view.URL = info.AuthURL
	}
	if info.BackendState == "Running" {
		for _, p := range info.Peer {
			n := card(p)
			if n.ID != "" && n.ID != view.Self.ID && len(n.IPs) > 0 {
				view.Peers = append(view.Peers, n)
			}
		}
		sort.Slice(view.Peers, func(i, j int) bool { return view.Peers[i].ID < view.Peers[j].ID })
	}
	return view, nil
}
