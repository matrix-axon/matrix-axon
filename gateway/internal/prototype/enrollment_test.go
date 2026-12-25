package prototype

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"go.etcd.io/bbolt"
)

const (
	phoneToken  = "a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718"
	tabletToken = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
	fcmToken    = "synthetic:fcm-registration_token"
)

// testGateway drives the whole v1 handler over a real store file. The provider
// is a function, so a test can answer late or act while a push is in flight.
type testGateway struct {
	t       *testing.T
	path    string
	master  []byte
	limits  limits
	handler http.Handler
	store   *bindingStore
	source  string

	mu     sync.Mutex
	clock  time.Time
	proofs map[string]string // attempt ID -> last challenge the device received
	sent   []target

	onChallenge func(attempt, proof string) verdict
	onSend      func(target) verdict
	logs        bytes.Buffer
}

func newTestGateway(t *testing.T, adjust func(*limits)) *testGateway {
	t.Helper()
	g := &testGateway{
		t: t, path: filepath.Join(t.TempDir(), "bindings.db"), master: bytes.Repeat([]byte{7}, masterKeyBytes),
		limits: provisionalLimits(), clock: time.UnixMilli(1_800_000_000_000), proofs: map[string]string{}, source: "192.0.2.1:9",
	}
	if adjust != nil {
		adjust(&g.limits)
	}
	g.open()
	t.Cleanup(func() { _ = g.store.close() })
	return g
}

func (g *testGateway) now() time.Time {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.clock
}

func (g *testGateway) advance(d time.Duration) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.clock = g.clock.Add(d)
}

func (g *testGateway) open() {
	g.t.Helper()
	keys, err := newKeyring(g.master)
	if err != nil {
		g.t.Fatal(err)
	}
	if g.store, err = openBindingStore(g.path, keys, g.limits, g.now); err != nil {
		g.t.Fatal(err)
	}
	logger := slog.New(slog.NewTextHandler(&g.logs, &slog.HandlerOptions{Level: slog.LevelDebug}))
	g.handler = newGatewayHandler(newAuthority(g.store, func(_ context.Context, _ target, attempt, proof string) verdict {
		g.mu.Lock()
		g.proofs[attempt] = proof
		g.mu.Unlock()
		if g.onChallenge != nil {
			return g.onChallenge(attempt, proof)
		}
		return verdict{Outcome: accepted}
	}, logger), func(_ context.Context, device target, _ sendRequest) verdict {
		g.mu.Lock()
		g.sent = append(g.sent, device)
		g.mu.Unlock()
		if g.onSend != nil {
			return g.onSend(device)
		}
		return verdict{Outcome: accepted}
	}, remoteSource)
}

func (g *testGateway) restart() {
	g.t.Helper()
	if err := g.store.close(); err != nil {
		g.t.Fatal(err)
	}
	g.open()
}

func (g *testGateway) post(path, capability string, body any) *httptest.ResponseRecorder {
	g.t.Helper()
	raw, err := json.Marshal(body)
	if err != nil {
		g.t.Fatal(err)
	}
	r := httptest.NewRequest(http.MethodPost, path, bytes.NewReader(raw))
	r.RemoteAddr = g.source
	if capability != "" {
		r.Header.Set("Authorization", "Bearer "+capability)
	}
	w := httptest.NewRecorder()
	g.handler.ServeHTTP(w, r)
	return w
}

func call[T any](g *testGateway, path, capability string, body any) T {
	g.t.Helper()
	w := g.post(path, capability, body)
	var result T
	if w.Code != http.StatusOK || json.Unmarshal(w.Body.Bytes(), &result) != nil {
		g.t.Fatalf("%s: HTTP %d %s", path, w.Code, w.Body)
	}
	if w.Header().Get("Cache-Control") != "no-store" {
		g.t.Fatalf("%s: the response can be cached", path)
	}
	return result
}

func phone(installation, attempt string) deviceFields {
	return deviceFields{InstallationID: installation, AttemptID: attempt, Provider: "apns", Environment: "production", DeviceToken: phoneToken}
}

func tablet(installation, attempt string) deviceFields {
	f := phone(installation, attempt)
	f.DeviceToken = tabletToken
	return f
}

func (g *testGateway) start(want outcome, request startRequest, capability string) startResult {
	g.t.Helper()
	result := call[startResult](g, startPath, capability, request)
	if result.Outcome != want || result.AttemptID != request.AttemptID {
		g.t.Fatalf("start = %+v, want %s", result, want)
	}
	return result
}

func (g *testGateway) complete(want outcome, device deviceFields, proof string) completeResult {
	g.t.Helper()
	result := call[completeResult](g, completePath, "", completeRequest{device, proof})
	if result.Outcome != want || (want == enrolled) != (result.Capability != "" && result.BindingID != "" && result.ExpiresAtMS != 0) {
		g.t.Fatalf("complete = %+v, want %s", result, want)
	}
	return result
}

func (g *testGateway) enroll(device deviceFields) completeResult {
	g.t.Helper()
	g.start(accepted, startRequest{deviceFields: device}, "")
	return g.complete(enrolled, device, g.proofs[device.AttemptID])
}

func (g *testGateway) enrollWith(device deviceFields, authorizer completeResult, supersede bool) completeResult {
	g.t.Helper()
	g.start(accepted, startRequest{device, authorizer.BindingID, supersede}, authorizer.Capability)
	return g.complete(enrolled, device, g.proofs[device.AttemptID])
}

func (g *testGateway) send(want outcome, installation, bindingID, capability string) sendResult {
	g.t.Helper()
	zero := int32(0)
	before := len(g.sent)
	result := call[sendResult](g, sendPath, capability, sendRequest{
		InstallationID: installation, BindingID: bindingID, Generation: "generation-" + bindingID, Operation: badgeUpdate, Badge: &zero,
	})
	if result.Outcome != want || result.BindingID != bindingID || result.Generation != "generation-"+bindingID {
		g.t.Fatalf("send = %+v, want %s", result, want)
	}
	if (want == bindingUnavailable || want == temporaryFailure) && g.onSend == nil && len(g.sent) != before {
		g.t.Fatal("a refused send reached the provider")
	}
	return result
}

func (g *testGateway) revoke(want outcome, installation string, b completeResult) {
	g.t.Helper()
	result := call[revokeResult](g, revokePath, b.Capability, revokeRequest{installation, b.BindingID})
	if result.Outcome != want || result.BindingID != b.BindingID {
		g.t.Fatalf("revoke = %+v, want %s", result, want)
	}
}

func (g *testGateway) limited(path, capability string, body any) {
	g.t.Helper()
	if w := g.post(path, capability, body); w.Code != http.StatusTooManyRequests || w.Header().Get("Retry-After") == "" {
		g.t.Fatalf("%s: HTTP %d, want a rate limit", path, w.Code)
	}
}

func TestEnrollmentRequiresTheDevice(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	device := phone("home", "attempt")
	w := g.post(startPath, "", startRequest{deviceFields: device})
	proof := g.proofs["attempt"]
	if len(proof) < 43 || strings.Contains(w.Body.String(), proof) {
		t.Fatalf("the start response disclosed the challenge or it is too short: %s", w.Body)
	}

	// Knowing the token, the installation and even the attempt is not enough.
	g.complete(enrollmentUnavailable, device, "guessed-proof")
	for name, change := range map[string]func(*deviceFields){
		"another device":       func(f *deviceFields) { f.DeviceToken = tabletToken },
		"another installation": func(f *deviceFields) { f.InstallationID = "elsewhere" },
		"another attempt":      func(f *deviceFields) { f.AttemptID = "other" },
		"another environment":  func(f *deviceFields) { f.Environment = "sandbox" },
		"another provider":     func(f *deviceFields) { f.Provider, f.Environment = "fcm", "" },
	} {
		t.Run(name, func(t *testing.T) {
			wrong := device
			change(&wrong)
			g.complete(enrollmentUnavailable, wrong, proof)
		})
	}

	b := g.complete(enrolled, device, proof)
	g.send(accepted, "home", b.BindingID, b.Capability)
	if got := g.sent[0]; got.provider != apnsProduction || got.token != phoneToken {
		t.Fatal("the send did not reach the enrolled device")
	}

	android := deviceFields{InstallationID: "home", AttemptID: "android", Provider: "fcm", DeviceToken: fcmToken}
	b = g.enroll(android)
	g.send(accepted, "home", b.BindingID, b.Capability)
	if got := g.sent[1]; got.provider != fcmAndroid || got.token != fcmToken {
		t.Fatal("the send did not reach the enrolled Android device")
	}
}

func TestCapabilityIsScopedToOneBinding(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	first := g.enroll(phone("home", "phone"))
	second := g.enrollWith(tablet("home", "tablet"), first, false)
	other := g.enroll(phone("elsewhere", "phone"))

	g.send(bindingUnavailable, "home", second.BindingID, first.Capability)
	g.send(bindingUnavailable, "elsewhere", first.BindingID, first.Capability)
	g.send(bindingUnavailable, "elsewhere", first.BindingID, other.Capability)
	g.send(bindingUnavailable, "home", first.BindingID, "")
	g.revoke(bindingUnavailable, "home", completeResult{BindingID: first.BindingID, Capability: second.Capability})
	g.revoke(bindingUnavailable, "elsewhere", first)
	// A capability from one installation cannot vouch for another.
	g.start(bindingUnavailable, startRequest{tablet("home", "forged"), first.BindingID, false}, other.Capability)
	g.start(bindingUnavailable, startRequest{tablet("elsewhere", "forged"), first.BindingID, false}, first.Capability)

	// The same device enrolled twice has two independent bindings.
	g.revoke(revoked, "home", first)
	g.send(bindingUnavailable, "home", first.BindingID, first.Capability)
	g.send(accepted, "home", second.BindingID, second.Capability)
	g.send(accepted, "elsewhere", other.BindingID, other.Capability)
}

func TestDuplicateRequestsConverge(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	device := phone("home", "attempt")
	first := g.start(accepted, startRequest{deviceFields: device}, "")
	proof := g.proofs["attempt"]
	if again := g.start(accepted, startRequest{deviceFields: device}, ""); again != first || g.proofs["attempt"] != proof {
		t.Fatal("a repeated start changed the attempt or sent a second challenge")
	}
	g.start(enrollmentUnavailable, startRequest{deviceFields: tablet("home", "attempt")}, "")

	results := make([]completeResult, 8)
	var wait sync.WaitGroup
	for i := range results {
		wait.Go(func() {
			w := g.post(completePath, "", completeRequest{device, proof})
			_ = json.Unmarshal(w.Body.Bytes(), &results[i])
		})
	}
	wait.Wait()
	for _, r := range results {
		if r.Outcome != enrolled || r != results[0] {
			t.Fatalf("concurrent completions disagree: %+v and %+v", r, results[0])
		}
	}
	if n := g.records(bindingBucket); n != 1 {
		t.Fatalf("%d bindings, want 1", n)
	}

	b := results[0]
	g.revoke(revoked, "home", b)
	g.revoke(revoked, "home", b)
	g.complete(enrollmentUnavailable, device, proof)
	g.send(bindingUnavailable, "home", b.BindingID, b.Capability)
}

func TestExpiry(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	late := phone("home", "late")
	g.start(accepted, startRequest{deviceFields: late}, "")
	g.advance(g.limits.challengeLifetime)
	g.complete(enrollmentUnavailable, late, g.proofs["late"])

	// The proof is good until its last millisecond, and a retry then has its
	// own window in case the first response was lost.
	device := phone("home", "in-time")
	g.start(accepted, startRequest{deviceFields: device}, "")
	g.advance(g.limits.challengeLifetime - time.Millisecond)
	b := g.complete(enrolled, device, g.proofs["in-time"])
	g.advance(g.limits.replayWindow - time.Millisecond)
	if again := g.complete(enrolled, device, g.proofs["in-time"]); again != b {
		t.Fatal("the retry did not recover the binding")
	}
	g.advance(time.Millisecond)
	g.complete(enrollmentUnavailable, device, g.proofs["in-time"])

	g.advance(time.UnixMilli(b.ExpiresAtMS - 1).Sub(g.now()))
	g.send(accepted, "home", b.BindingID, b.Capability)
	g.advance(time.Millisecond)
	g.send(bindingUnavailable, "home", b.BindingID, b.Capability)
	g.start(bindingUnavailable, startRequest{device, b.BindingID, false}, b.Capability)
	g.revoke(bindingUnavailable, "home", b)

	// The write above also cleared everything that had expired.
	g.start(accepted, startRequest{deviceFields: tablet("home", "last")}, "")
	for bucket, want := range map[string]int{"enrollments": 1, "bindings": 0, "members": 0, "expiry": 1} {
		if n := g.records([]byte(bucket)); n != want {
			t.Errorf("%s holds %d records, want %d", bucket, n, want)
		}
	}
	if n := g.attempts(false); n != 1 {
		t.Errorf("attempt count = %d, want 1", n)
	}
}

func (g *testGateway) records(bucket []byte) int {
	n := 0
	if err := g.store.db.View(func(tx *bbolt.Tx) error {
		return tx.Bucket(bucket).ForEach(func(_, _ []byte) error { n++; return nil })
	}); err != nil {
		g.t.Fatal(err)
	}
	return n
}

func (g *testGateway) attempts(verified bool) (n uint64) {
	if err := g.store.db.View(func(tx *bbolt.Tx) error {
		n = attemptCount(tx, verified)
		return nil
	}); err != nil {
		g.t.Fatal(err)
	}
	return n
}

func TestChallengeResults(t *testing.T) {
	t.Parallel()
	for _, test := range []struct {
		result      outcome
		completable bool
	}{
		{accepted, true},
		{temporaryFailure, true}, // the push may still arrive
		{providerFailure, true},
		{invalidTarget, false},
		{apnsUnregistered, false},
		{configurationFailure, false},
	} {
		t.Run(string(test.result), func(t *testing.T) {
			t.Parallel()
			g := newTestGateway(t, nil)
			g.onChallenge = func(string, string) verdict { return verdict{Outcome: test.result} }
			device := phone("home", "attempt")
			started := g.start(test.result, startRequest{deviceFields: device}, "")
			want := enrollmentUnavailable
			if test.completable {
				want = enrolled
			}
			if (started.ExpiresAtMS != 0) != test.completable {
				t.Fatal("the expiry should say whether the attempt is still pending")
			}
			g.complete(want, device, g.proofs["attempt"])
		})
	}
}

func TestLateProviderResults(t *testing.T) {
	t.Parallel()
	device := phone("home", "attempt")

	t.Run("a rejection after completion", func(t *testing.T) {
		g := newTestGateway(t, nil)
		var b completeResult
		g.onChallenge = func(_, proof string) verdict {
			b = g.complete(enrolled, device, proof)
			return verdict{Outcome: invalidTarget}
		}
		g.start(invalidTarget, startRequest{deviceFields: device}, "")
		g.send(accepted, "home", b.BindingID, b.Capability)
		if g.complete(enrolled, device, g.proofs["attempt"]) != b {
			t.Fatal("the late rejection dropped the completed attempt")
		}
	})

	t.Run("a rejection for an expired attempt whose ID was reused", func(t *testing.T) {
		g := newTestGateway(t, nil)
		g.onChallenge = func(string, string) verdict {
			g.onChallenge = nil
			g.advance(g.limits.challengeLifetime)
			g.start(accepted, startRequest{deviceFields: device}, "")
			return verdict{Outcome: invalidTarget}
		}
		g.start(invalidTarget, startRequest{deviceFields: device}, "")
		g.complete(enrolled, device, g.proofs["attempt"])
	})

	t.Run("a send result after the binding was superseded", func(t *testing.T) {
		g := newTestGateway(t, nil)
		old := g.enroll(device)
		millis := int64(2456)
		var current completeResult
		g.onSend = func(target) verdict {
			g.onSend = nil
			current = g.enrollWith(phone("home", "again"), old, true)
			return verdict{Outcome: apnsUnregistered, InvalidatedAtMS: &millis}
		}
		// The result names the binding and generation it was sent for, and
		// leaves the newer binding alone.
		result := g.send(apnsUnregistered, "home", old.BindingID, old.Capability)
		if result.InvalidatedAtMS == nil || *result.InvalidatedAtMS != millis {
			t.Fatal("the invalidation timestamp was lost")
		}
		g.send(accepted, "home", current.BindingID, current.Capability)
		g.send(bindingUnavailable, "home", old.BindingID, old.Capability)
	})
}

func TestRevocationStopsAQueuedSend(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	b := g.enroll(phone("home", "attempt"))
	g.onSend = func(device target) verdict {
		if err := device.recheck(); err != nil {
			t.Fatal(err)
		}
		g.revoke(revoked, "home", b)
		return verdict{Outcome: outcomeFor(device.recheck())}
	}
	g.send(bindingUnavailable, "home", b.BindingID, b.Capability)
}

func TestSupersession(t *testing.T) {
	t.Parallel()

	t.Run("token rotation revokes the old binding on completion", func(t *testing.T) {
		g := newTestGateway(t, nil)
		old := g.enroll(phone("home", "first"))
		rotated := tablet("home", "rotated")
		g.start(accepted, startRequest{rotated, old.BindingID, true}, old.Capability)
		g.send(accepted, "home", old.BindingID, old.Capability)
		b := g.complete(enrolled, rotated, g.proofs["rotated"])
		g.send(bindingUnavailable, "home", old.BindingID, old.Capability)
		g.send(accepted, "home", b.BindingID, b.Capability)
		g.revoke(revoked, "home", old)
	})

	t.Run("one binding per device in an installation", func(t *testing.T) {
		g := newTestGateway(t, nil)
		sponsor := g.enroll(tablet("home", "tablet"))
		first := g.enrollWith(phone("home", "first"), sponsor, false)
		upper := phone("home", "second")
		upper.DeviceToken = strings.ToUpper(upper.DeviceToken)
		second := g.enrollWith(upper, sponsor, false)
		g.send(bindingUnavailable, "home", first.BindingID, first.Capability)
		g.send(accepted, "home", second.BindingID, second.Capability)
		g.send(accepted, "home", sponsor.BindingID, sponsor.Capability)
	})

	t.Run("two rotations of one binding leave one successor", func(t *testing.T) {
		g := newTestGateway(t, nil)
		old := g.enroll(phone("home", "first"))
		stale := phone("home", "stale")
		stale.DeviceToken = strings.Repeat("0f", 32)
		g.start(accepted, startRequest{stale, old.BindingID, true}, old.Capability)
		b := g.enrollWith(tablet("home", "winner"), old, true)
		g.complete(enrollmentUnavailable, stale, g.proofs["stale"])
		g.send(accepted, "home", b.BindingID, b.Capability)
	})

	t.Run("a stale attempt cannot replace the device's newer binding", func(t *testing.T) {
		g := newTestGateway(t, nil)
		sponsor := g.enroll(tablet("home", "tablet"))
		stale := phone("home", "stale")
		g.start(accepted, startRequest{stale, sponsor.BindingID, false}, sponsor.Capability)
		b := g.enrollWith(phone("home", "winner"), sponsor, false)
		g.complete(enrollmentUnavailable, stale, g.proofs["stale"])
		g.send(accepted, "home", b.BindingID, b.Capability)
	})

	t.Run("sign-out during a renewal wins", func(t *testing.T) {
		g := newTestGateway(t, nil)
		old := g.enroll(phone("home", "first"))
		renewal := phone("home", "renewal")
		g.start(accepted, startRequest{renewal, old.BindingID, true}, old.Capability)
		g.revoke(revoked, "home", old)
		g.complete(enrollmentUnavailable, renewal, g.proofs["renewal"])
	})
}

func TestClaimedInstallationGainsNothing(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, func(l *limits) { l.bindingsPerInstallation = 1 })
	owner := g.enroll(phone("home", "owner"))

	// Installation IDs are public. A stranger who claims one with the same
	// device, or with others, neither replaces a binding nor fills the quota.
	claimed := g.enroll(phone("home", "claimed"))
	g.enroll(tablet("home", "claimed-again"))
	g.send(accepted, "home", owner.BindingID, owner.Capability)
	g.revoke(revoked, "home", claimed)
	g.send(accepted, "home", owner.BindingID, owner.Capability)

	g.start(quotaExceeded, startRequest{tablet("home", "over"), owner.BindingID, false}, owner.Capability)
	if _, challenged := g.proofs["over"]; challenged {
		t.Fatal("an attempt over the quota challenged the device")
	}
	g.enrollWith(tablet("home", "rotated"), owner, true)
}

func TestQuotaIsCheckedAgainAtCompletion(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, func(l *limits) { l.bindingsPerInstallation = 2 })
	first := g.enroll(phone("home", "first"))
	second, third := tablet("home", "second"), tablet("home", "third")
	third.DeviceToken = strings.Repeat("0f", 32)
	g.start(accepted, startRequest{second, first.BindingID, false}, first.Capability)
	g.start(accepted, startRequest{third, first.BindingID, false}, first.Capability)
	g.complete(enrolled, second, g.proofs["second"])
	g.complete(quotaExceeded, third, g.proofs["third"])
	// Freeing a slot lets the same proof finish.
	g.revoke(revoked, "home", first)
	g.complete(enrolled, third, g.proofs["third"])
}

func TestRestartRecovery(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	kept, dropped := g.enroll(phone("home", "kept")), g.enroll(tablet("home", "dropped"))
	pending := phone("elsewhere", "pending")
	g.start(accepted, startRequest{deviceFields: pending}, "")
	g.revoke(revoked, "home", dropped)

	g.restart()
	g.send(accepted, "home", kept.BindingID, kept.Capability)
	g.send(bindingUnavailable, "home", dropped.BindingID, dropped.Capability)
	g.revoke(revoked, "home", dropped)
	g.complete(enrolled, pending, g.proofs["pending"])
	if g.complete(enrolled, phone("home", "kept"), g.proofs["kept"]) != kept {
		t.Fatal("a completion retried across a restart did not recover its binding")
	}

	if err := g.store.close(); err != nil {
		t.Fatal(err)
	}
	keys, err := newKeyring(bytes.Repeat([]byte{8}, masterKeyBytes))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := openBindingStore(g.path, keys, g.limits, g.now); err == nil {
		t.Fatal("the store opened with the wrong master key")
	}
	g.open()
	g.send(accepted, "home", kept.BindingID, kept.Capability)
}

func TestStoreOutageIsTemporary(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	b := g.enroll(phone("home", "attempt"))
	pending := tablet("home", "pending")
	g.start(accepted, startRequest{deviceFields: pending}, "")
	if err := g.store.close(); err != nil {
		t.Fatal(err)
	}
	g.send(temporaryFailure, "home", b.BindingID, b.Capability)
	g.revoke(temporaryFailure, "home", b)
	g.complete(temporaryFailure, pending, g.proofs["pending"])
	g.start(temporaryFailure, startRequest{deviceFields: tablet("home", "new")}, "")
	g.start(temporaryFailure, startRequest{tablet("home", "new"), b.BindingID, false}, b.Capability)
	// A forgery is a confirmed answer that needs no store.
	g.send(bindingUnavailable, "home", b.BindingID, "forged")

	g.open()
	g.send(accepted, "home", b.BindingID, b.Capability)
	g.complete(enrolled, pending, g.proofs["pending"])
}

func TestCorruptRecordIsNotABindingVerdict(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	b := g.enroll(phone("home", "attempt"))
	if err := g.store.db.Update(func(tx *bbolt.Tx) error {
		return tx.Bucket(bindingBucket).Put([]byte(b.BindingID), []byte(`{"provider":"`+phoneToken+`"}`))
	}); err != nil {
		t.Fatal(err)
	}
	g.send(temporaryFailure, "home", b.BindingID, b.Capability)
	if strings.Contains(g.logs.String(), phoneToken) {
		t.Fatal("the fault log quoted the record")
	}
	// Once it expires, it must not fail every later write.
	g.advance(g.limits.bindingLifetime)
	g.enroll(tablet("home", "later"))
}

func TestRateLimits(t *testing.T) {
	t.Parallel()

	t.Run("requests per source and endpoint", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.sourceRequests = rate{2, time.Minute} })
		b := g.enroll(phone("home", "attempt"))
		g.send(bindingUnavailable, "home", "guess", "forged")
		g.send(bindingUnavailable, "home", "guess", "forged")
		body := sendRequest{}
		g.limited(sendPath, b.Capability, body)
		g.revoke(revoked, "home", b) // sends do not hold back revocations
		g.source = "192.0.2.2:9"
		g.send(bindingUnavailable, "home", b.BindingID, b.Capability)
		g.source = "192.0.2.1:9"
		g.advance(time.Minute)
		g.send(bindingUnavailable, "home", b.BindingID, b.Capability)
	})

	t.Run("unverified starts per source", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.unverifiedStarts = rate{2, time.Minute} })
		b := g.enroll(phone("home", "one"))
		g.start(accepted, startRequest{deviceFields: tablet("other", "two")}, "")
		g.limited(startPath, "", startRequest{deviceFields: tablet("third", "three")})
		if _, challenged := g.proofs["three"]; challenged {
			t.Fatal("a limited start challenged the device")
		}
		g.enrollWith(tablet("home", "four"), b, false) // a verified installation has its own
	})

	t.Run("verified starts per installation", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.verifiedStarts = rate{1, time.Minute} })
		b := g.enroll(phone("home", "one"))
		g.enrollWith(tablet("home", "two"), b, false)
		g.limited(startPath, b.Capability, startRequest{tablet("home", "three"), b.BindingID, false})
	})

	t.Run("challenges per device", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.deviceStarts = rate{2, time.Minute} })
		b := g.enroll(phone("home", "one"))
		g.source = "192.0.2.2:9"
		g.start(accepted, startRequest{deviceFields: phone("stranger", "two")}, "")
		g.source = "192.0.2.3:9"
		upper := phone("stranger", "three")
		upper.DeviceToken = strings.ToUpper(upper.DeviceToken)
		g.limited(startPath, "", startRequest{deviceFields: upper})
		g.enrollWith(phone("home", "renewal"), b, true) // the owner can still renew
	})

	t.Run("pending attempts", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.pendingUnverified = 2 })
		b := g.enroll(phone("home", "one"))
		g.start(accepted, startRequest{deviceFields: phone("other", "two")}, "")
		g.limited(startPath, "", startRequest{deviceFields: phone("third", "three")})
		g.enrollWith(tablet("home", "four"), b, false)
		g.advance(g.limits.challengeLifetime)
		g.start(accepted, startRequest{deviceFields: phone("third", "three")}, "")
	})

	t.Run("sends per binding", func(t *testing.T) {
		g := newTestGateway(t, func(l *limits) { l.bindingSends = rate{1, time.Minute} })
		b := g.enroll(phone("home", "one"))
		other := g.enrollWith(tablet("home", "two"), b, false)
		zero := int32(0)
		// A caller without the capability cannot spend the allowance.
		g.send(bindingUnavailable, "home", b.BindingID, "forged")
		g.send(accepted, "home", b.BindingID, b.Capability)
		g.limited(sendPath, b.Capability, sendRequest{InstallationID: "home", BindingID: b.BindingID, Generation: "g", Operation: badgeUpdate, Badge: &zero})
		g.send(accepted, "home", other.BindingID, other.Capability)
		if len(g.sent) != 2 {
			t.Fatalf("%d provider sends, want 2", len(g.sent))
		}
	})
}

func TestLimiterMemoryIsBounded(t *testing.T) {
	t.Parallel()
	now := time.UnixMilli(1)
	l := newLimiter(rate{1, time.Minute}, func() time.Time { return now })
	for i := range maxLimiterKeys {
		if err := l.take(fmt.Sprint(i)); err != nil {
			t.Fatal(err)
		}
	}
	if l.take("overflow") != nil || l.take("another") == nil {
		t.Fatal("keys past the cap should share one count")
	}
	var limited rateLimited
	if err := l.take("0"); !errors.As(err, &limited) || limited.retryAfter != time.Minute || len(l.counts) > maxLimiterKeys+1 {
		t.Fatalf("limited = %+v with %d keys", limited, len(l.counts))
	}
	now = now.Add(time.Minute)
	if l.take("another") != nil {
		t.Fatal("the window did not reset")
	}
}

func TestRemoteSource(t *testing.T) {
	t.Parallel()
	for addr, want := range map[string]string{
		"192.0.2.1:443":                "192.0.2.1",
		"[::ffff:192.0.2.1]:443":       "192.0.2.1",
		"[2001:db8:1:2:3:4:5:6]:443":   "2001:db8:1:2::/64",
		"[2001:db8:1:2:ffff::1%x]:443": "2001:db8:1:2::/64",
		"@":                            "unknown",
	} {
		if got := remoteSource(&http.Request{RemoteAddr: addr}); got != want {
			t.Errorf("remoteSource(%q) = %q, want %q", addr, got, want)
		}
	}
}

func TestEnrollmentRequestBoundary(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, nil)
	const device = `"installation_id":"home","attempt_id":"a","provider":"apns","environment":"production","device_token":"` + phoneToken + `"`
	const fcm = `"installation_id":"home","attempt_id":"a","provider":"fcm","device_token":"token"`
	for name, test := range map[string]struct{ path, authorization, body string }{
		"unknown field":            {startPath, "", `{` + device + `,"proof":"synthetic-secret"}`},
		"second JSON value":        {startPath, "", `{` + device + `} {}`},
		"oversize":                 {startPath, "", `{` + device + `}` + strings.Repeat(" ", maxEnrollmentBytes)},
		"unknown provider":         {startPath, "", `{` + strings.Replace(device, "apns", "hms", 1) + `}`},
		"APNs without environment": {startPath, "", `{` + strings.Replace(device, `"environment":"production",`, "", 1) + `}`},
		"FCM with environment":     {startPath, "", `{` + fcm + `,"environment":"production"}`},
		"APNs token with a path":   {startPath, "", `{` + strings.Replace(device, phoneToken, "../device/a1", 1) + `}`},
		"FCM token with a space":   {startPath, "", `{` + strings.Replace(fcm, `"token"`, `" token"`, 1) + `}`},
		"NUL in the installation":  {startPath, "", `{` + strings.Replace(device, "home", `ho\u0000me`, 1) + `}`},
		"authorizer, no header":    {startPath, "", `{` + device + `,"authorizing_binding_id":"b"}`},
		"header, no authorizer":    {startPath, "Bearer x", `{` + device + `}`},
		"supersede, no authorizer": {startPath, "", `{` + device + `,"supersede":true}`},
		"no challenge":             {completePath, "", `{` + device + `}`},
		"no binding":               {revokePath, "Bearer x", `{"installation_id":"home"}`},
	} {
		t.Run(name, func(t *testing.T) {
			r := httptest.NewRequest(http.MethodPost, test.path, strings.NewReader(test.body))
			if test.authorization != "" {
				r.Header.Set("Authorization", test.authorization)
			}
			w := httptest.NewRecorder()
			g.handler.ServeHTTP(w, r)
			if w.Code != http.StatusBadRequest || strings.Contains(w.Body.String(), "synthetic-secret") {
				t.Fatalf("HTTP %d %s", w.Code, w.Body)
			}
		})
	}
	if n := g.records(enrollmentBucket); n != 0 || len(g.proofs) != 0 {
		t.Fatal("an invalid request created an attempt")
	}
}

func TestSecretsStayOutOfLogsAndStorage(t *testing.T) {
	t.Parallel()
	g := newTestGateway(t, func(l *limits) { l.bindingSends = rate{1, time.Minute} })
	b := g.enroll(phone("home", "attempt"))
	android := deviceFields{InstallationID: "home", AttemptID: "android", Provider: "fcm", DeviceToken: fcmToken}
	g.start(accepted, startRequest{deviceFields: android}, "")
	zero := int32(0)
	send := sendRequest{InstallationID: "home", BindingID: b.BindingID, Generation: "g", Operation: badgeUpdate, Badge: &zero}
	g.send(accepted, "home", b.BindingID, b.Capability)
	g.limited(sendPath, b.Capability, send)
	g.complete(enrollmentUnavailable, android, "synthetic-wrong-proof")
	g.revoke(bindingUnavailable, "home", completeResult{BindingID: b.BindingID, Capability: "synthetic-forged-capability"})

	secrets := []string{
		phoneToken, fcmToken, b.Capability, g.proofs["attempt"], g.proofs["android"],
		"synthetic-wrong-proof", "synthetic-forged-capability", string(g.master),
	}
	stored, err := os.ReadFile(g.path)
	if err != nil {
		t.Fatal(err)
	}
	if err := g.store.close(); err != nil {
		t.Fatal(err)
	}
	g.revoke(temporaryFailure, "home", b)
	logged := g.logs.String()
	for _, want := range []string{"outcome=enrolled", "outcome=rate_limited", "outcome=enrollment_unavailable", "gateway fault"} {
		if !strings.Contains(logged, want) {
			t.Errorf("the log has no %q line", want)
		}
	}
	for i, secret := range secrets {
		if strings.Contains(logged, secret) {
			t.Errorf("secret %d reached the logs", i)
		}
		if bytes.Contains(stored, []byte(secret)) {
			t.Errorf("secret %d is readable in the store file", i)
		}
	}
	if !bytes.Contains(stored, []byte(b.BindingID)) {
		t.Error("the store file check read no records")
	}
}
