package prototype

import (
	"fmt"
	"net"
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
	pendingUnverified       int // retained attempts, across all sources
	pendingVerified         int

	sourceRequests   rate // per source and endpoint, before authorization
	unverifiedStarts rate // per source
	verifiedStarts   rate // per verified installation
	deviceStarts     rate // challenges per device
	bindingSends     rate // per enrolled device
}

func provisionalLimits() limits {
	return limits{
		challengeLifetime:       10 * time.Minute,
		replayWindow:            10 * time.Minute,
		bindingLifetime:         90 * 24 * time.Hour,
		bindingsPerInstallation: 100,
		pendingUnverified:       2000,
		pendingVerified:         2000,
		sourceRequests:          rate{600, time.Minute},
		unverifiedStarts:        rate{20, 10 * time.Minute},
		verifiedStarts:          rate{60, 10 * time.Minute},
		deviceStarts:            rate{5, 10 * time.Minute},
		bindingSends:            rate{120, time.Minute},
	}
}

type rateLimited struct{ retryAfter time.Duration }

func (e rateLimited) Error() string { return fmt.Sprintf("rate limited for %s", e.retryAfter) }

const maxLimiterKeys = 10_000

// limiter counts requests per key in a fixed window. Keys can come from
// strangers, so once a window holds maxLimiterKeys the rest share one count.
type limiter struct {
	rate rate
	now  func() time.Time

	mu     sync.Mutex
	ends   time.Time
	counts map[string]int
}

func newLimiter(r rate, now func() time.Time) *limiter {
	return &limiter{rate: r, now: now}
}

func (l *limiter) take(key string) error {
	l.mu.Lock()
	defer l.mu.Unlock()
	now := l.now()
	if l.counts == nil || !now.Before(l.ends) {
		l.ends, l.counts = now.Add(l.rate.per), make(map[string]int)
	}
	if _, seen := l.counts[key]; !seen && len(l.counts) >= maxLimiterKeys {
		key = "" // no caller uses an empty key
	}
	if l.counts[key] >= l.rate.count {
		return rateLimited{l.ends.Sub(now)}
	}
	l.counts[key]++
	return nil
}

// remoteSource is the peer address, with IPv6 grouped by /64 because one host
// usually controls a whole /64. Behind a reverse proxy every peer is the
// proxy, so the deployment must supply a source function that trusts only it.
func remoteSource(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return "unknown"
	}
	addr, err := netip.ParseAddr(host)
	if err != nil {
		return "unknown"
	}
	addr = addr.Unmap().WithZone("")
	if addr.Is4() {
		return addr.String()
	}
	prefix, err := addr.Prefix(64)
	if err != nil {
		return "unknown"
	}
	return prefix.String()
}
