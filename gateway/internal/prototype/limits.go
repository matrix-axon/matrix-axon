package prototype

import (
	"fmt"
	"math"
	"net/http"
	"net/netip"
	"sync"
	"time"
)

type rate struct {
	count int
	per   time.Duration
}

// limits are provisional. ADR 0151 settles lifetimes, quotas and rates from
// pilot evidence before public enrollment.
type limits struct {
	challengeLifetime time.Duration // from start to the last accepted proof
	replayWindow      time.Duration // how long a completed proof recovers its binding
	bindingLifetime   time.Duration

	bindingsPerInstallation int // live bindings in one verified installation
	bindingsPerDevice       int // live bindings to one device, across installations
	pendingUnverified       int // attempts not yet completed, across all sources
	pendingVerified         int // the same, across all verified installations
	pendingPerInstallation  int // the same, in one verified installation

	sourceRequests   rate // per source and endpoint, without a capability or proof
	unverifiedStarts rate // per source
	networkSources   int  // an IPv6 /48 gets the allowance of this many sources
	verifiedStarts   rate // per verified installation
	deviceStarts     rate // starts per device
	bindingSends     rate // per binding
	provenWrites     rate // revocations per binding, and completions per attempt
	openKeys         int  // keys strangers can add to one rate count
}

func provisionalLimits() limits {
	return limits{
		challengeLifetime:       10 * time.Minute,
		replayWindow:            10 * time.Minute,
		bindingLifetime:         90 * 24 * time.Hour,
		bindingsPerInstallation: 100,
		bindingsPerDevice:       10,
		pendingUnverified:       2000,
		pendingVerified:         2000,
		pendingPerInstallation:  20,
		sourceRequests:          rate{600, time.Minute},
		unverifiedStarts:        rate{20, 10 * time.Minute},
		networkSources:          4,
		verifiedStarts:          rate{60, 10 * time.Minute},
		deviceStarts:            rate{5, 10 * time.Minute},
		bindingSends:            rate{120, time.Minute},
		provenWrites:            rate{20, time.Minute},
		openKeys:                10_000,
	}
}

type rateLimited struct{ retryAfter time.Duration }

func (e rateLimited) Error() string { return fmt.Sprintf("rate limited for %s", e.retryAfter) }

// limiter counts requests per key in a fixed window.
type limiter struct {
	rate    rate
	maxKeys int
	now     func() time.Time

	mu     sync.Mutex
	ends   time.Time
	counts map[string]int
}

// newOpenLimiter is for keys a stranger can make up. Once a window holds
// maxKeys, the rest share one count, so no caller who has proved something to
// the gateway may depend on it.
func newOpenLimiter(r rate, maxKeys int, now func() time.Time) *limiter {
	return &limiter{rate: r, maxKeys: maxKeys, now: now}
}

// newProvenLimiter is for keys that take a capability or a proof to use. What
// the gateway has issued bounds them, so callers never have to share a count.
func newProvenLimiter(r rate, now func() time.Time) *limiter {
	return &limiter{rate: r, maxKeys: math.MaxInt, now: now}
}

func (l *limiter) take(key string) error { return l.spend(key, 1) }

// check reports whether take would be refused, without counting or adding a key.
func (l *limiter) check(key string) error { return l.spend(key, 0) }

func (l *limiter) spend(key string, amount int) error {
	l.mu.Lock()
	defer l.mu.Unlock()
	now := l.now()
	if l.counts == nil || !now.Before(l.ends) {
		l.ends, l.counts = now.Add(l.rate.per), make(map[string]int)
	}
	if _, seen := l.counts[key]; !seen && len(l.counts) >= l.maxKeys {
		key = "" // no caller uses an empty key
	}
	if l.counts[key] >= l.rate.count {
		return rateLimited{l.ends.Sub(now)}
	}
	if amount > 0 {
		l.counts[key] += amount
	}
	return nil
}

// sourceLimiter counts requests by where they come from.
type sourceLimiter struct {
	hosts, networks *limiter
}

func newSourceLimiter(r rate, l limits, now func() time.Time) *sourceLimiter {
	return &sourceLimiter{
		hosts:    newOpenLimiter(r, l.openKeys, now),
		networks: newOpenLimiter(rate{r.count * l.networkSources, r.per}, l.openKeys, now),
	}
}

func (l *sourceLimiter) take(from source) error {
	if from.network != "" {
		// The host comes first so that one busy host cannot use up its
		// network's allowance, and is counted last so that a refused network
		// cannot fill the host map.
		if err := l.hosts.check(from.host); err != nil {
			return err
		}
		if err := l.networks.take(from.network); err != nil {
			return err
		}
	}
	return l.hosts.take(from.host)
}

// source groups IPv6 by /64, because one host usually controls a whole /64,
// and again by /48, because one customer often controls that. Network is empty
// for IPv4.
type source struct{ host, network string }

func sourceOf(addr netip.Addr) source {
	addr = addr.Unmap().WithZone("")
	if !addr.Is6() {
		return source{host: addr.String()}
	}
	host, _ := addr.Prefix(64) // cannot fail for an IPv6 address
	network, _ := addr.Prefix(48)
	return source{host.String(), network.String()}
}

// peerAddr is the address of the connection, or the zero Addr if there is
// none. Behind a reverse proxy every peer is the proxy, so the deployment must
// supply a function that trusts only it.
func peerAddr(r *http.Request) netip.Addr {
	peer, _ := netip.ParseAddrPort(r.RemoteAddr)
	return peer.Addr()
}
