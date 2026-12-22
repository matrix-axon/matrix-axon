package prototype

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	fcm "github.com/appleboy/go-fcm"
	"github.com/appleboy/gorush/logx"
	"github.com/sideshow/apns2"
	"github.com/sirupsen/logrus"
	"golang.org/x/oauth2"
)

const (
	deviceToken         = "synthetic-device-token"
	capability          = "Bearer synthetic-binding-capability"
	providerCredential  = "synthetic-provider-credential"
	appleProductionHost = "api.push.apple.com"
	appleSandboxHost    = "api.sandbox.push.apple.com"
	googleHost          = "fcm.googleapis.com"
)

type providerRequest struct {
	host, path, method, protocol string
	headers                      http.Header
	body                         []byte
}

type providerReply struct {
	status            int
	body              string
	stall             bool
	recoverAfterFirst bool
	calls             atomic.Int32
	requests          chan providerRequest
}

type fakeProviders struct {
	reply     atomic.Pointer[providerReply]
	transport http.RoundTripper
	local     *url.URL
}

func newFakeProviders(t *testing.T) *fakeProviders {
	t.Helper()
	fake := &fakeProviders{}
	server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		reply := fake.reply.Load()
		if reply == nil {
			t.Error("unexpected provider request")
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		body, err := io.ReadAll(r.Body)
		if err != nil {
			t.Error("could not read provider request")
			return
		}
		calls := reply.calls.Add(1)
		reply.requests <- providerRequest{r.Host, r.URL.Path, r.Method, r.Proto, r.Header.Clone(), body}
		if reply.stall {
			<-r.Context().Done()
			return
		}
		if reply.recoverAfterFirst && calls > 1 {
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"name":"projects/example/messages/1"}`)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(reply.status)
		_, _ = io.WriteString(w, reply.body)
	}))
	server.EnableHTTP2 = true
	server.StartTLS()
	t.Cleanup(server.Close)
	fake.transport = server.Client().Transport
	var err error
	fake.local, err = url.Parse(server.URL)
	if err != nil {
		t.Fatal(err)
	}
	return fake
}

func (f *fakeProviders) RoundTrip(req *http.Request) (*http.Response, error) {
	switch req.URL.Host {
	case appleProductionHost, appleSandboxHost, googleHost:
	default:
		return nil, fmt.Errorf("unexpected provider host")
	}
	copy := req.Clone(req.Context())
	copy.Host = req.URL.Host
	copy.URL.Scheme, copy.URL.Host = f.local.Scheme, f.local.Host
	return f.transport.RoundTrip(copy)
}

func (f *fakeProviders) respond(status int, body string) *providerReply {
	reply := &providerReply{status: status, body: body, requests: make(chan providerRequest, 8)}
	f.reply.Store(reply)
	return reply
}

func (r *providerReply) request(t *testing.T) providerRequest {
	t.Helper()
	select {
	case request := <-r.requests:
		return request
	default:
		t.Fatal("provider did not receive a request")
		return providerRequest{}
	}
}

type requestFixture struct {
	Headers map[string]string `json:"headers"`
	Body    json.RawMessage   `json:"body"`
}

type responseFixture struct {
	Name        string `json:"name"`
	Provider    string `json:"provider"`
	Status      int    `json:"status"`
	Body        string `json:"body"`
	Outcome     string `json:"outcome"`
	TimestampMS *int64 `json:"timestamp_ms"`
}

func TestGorushPrototype(t *testing.T) {
	var fixtures struct {
		Requests  map[string]requestFixture `json:"requests"`
		Responses []responseFixture         `json:"responses"`
	}
	raw, err := os.ReadFile("../../../tests/fixtures/mobile-push-delivery.json")
	if err != nil {
		t.Fatal(err)
	}
	if err = json.Unmarshal(raw, &fixtures); err != nil {
		t.Fatal(err)
	}

	fake := newFakeProviders(t)
	client := &http.Client{Transport: fake, Timeout: 5 * time.Second}
	google, err := fcm.NewClient(t.Context(), fcm.WithProjectID("example"), fcm.WithHTTPClient(client),
		fcm.WithTokenSource(oauth2.StaticTokenSource(&oauth2.Token{AccessToken: providerCredential})))
	if err != nil {
		t.Fatal(err)
	}
	var capturedLogs bytes.Buffer
	for _, logger := range []*logrus.Logger{logx.LogAccess, logx.LogError} {
		previousOutput, previousLevel := logger.Out, logger.GetLevel()
		logger.SetOutput(&capturedLogs)
		logger.SetLevel(logrus.DebugLevel)
		t.Cleanup(func() {
			logger.SetOutput(previousOutput)
			logger.SetLevel(previousLevel)
		})
	}
	adapter, err := newGorushAdapter(&apns2.Client{HTTPClient: client}, google, 3*time.Second, 2)
	if err != nil {
		t.Fatal(err)
	}

	alert := sendRequest{
		InstallationID: "fixture-installation", BindingID: "fixture-binding", Generation: "fixture-generation",
		Operation: activityAlert, AccountID: "00000000-0000-0000-0000-000000000001",
		RoomID: "!room:example", EventID: "$event", ThreadRootID: "$thread",
	}
	appleAlert := alert
	badge := int32(7)
	appleAlert.Badge = &badge
	clear := alert
	clear.Operation, clear.EventID, clear.ThreadRootID = roomRead, "", ""
	appleBadge := clear
	zero := int32(0)
	appleBadge.Operation, appleBadge.AccountID, appleBadge.RoomID, appleBadge.Badge = badgeUpdate, "", "", &zero

	for _, test := range []struct {
		fixture, host string
		device        provider
		request       sendRequest
	}{
		{"apns_alert", appleProductionHost, apnsProduction, appleAlert},
		{"apns_alert", appleSandboxHost, apnsSandbox, appleAlert},
		{"apns_badge_clear", appleProductionHost, apnsProduction, appleBadge},
		{"fcm_alert", googleHost, fcmAndroid, alert},
		{"fcm_room_read", googleHost, fcmAndroid, clear},
	} {
		t.Run(test.fixture+"/"+test.host, func(t *testing.T) {
			var body string
			if test.device == fcmAndroid {
				body = `{"name":"projects/example/messages/1"}`
			}
			reply := fake.respond(http.StatusOK, body)
			result, _ := submit(t, adapter.deliver, target{test.device, deviceToken}, test.request)
			if result.Outcome != accepted || reply.calls.Load() != 1 {
				t.Fatalf("outcome = %s, provider calls = %d", result.Outcome, reply.calls.Load())
			}
			fixture := fixtures.Requests[test.fixture]
			if test.device == fcmAndroid {
				fixture = fcmSDKFixture(t, fixture)
			}
			checkRequest(t, reply.request(t), test.host, fixture)
		})
	}

	t.Run("silent APNs enrollment challenge", func(t *testing.T) {
		reply := fake.respond(http.StatusOK, "")
		const proof = "synthetic-enrollment-proof"
		if result := adapter.challenge(t.Context(), target{apnsSandbox, deviceToken}, "fixture-attempt", proof); result.Outcome != accepted {
			t.Fatalf("outcome = %s", result.Outcome)
		}
		checkRequest(t, reply.request(t), appleSandboxHost, requestFixture{
			Headers: map[string]string{"apns-topic": appTopic, "apns-push-type": "background", "apns-priority": "5"},
			Body:    json.RawMessage(`{"aps":{"content-available":1},"axon_kind":"enrollment_challenge","attempt_id":"fixture-attempt","challenge":"synthetic-enrollment-proof"}`),
		})
	})

	t.Run("data-only FCM enrollment challenge", func(t *testing.T) {
		reply := fake.respond(http.StatusOK, `{"name":"projects/example/messages/1"}`)
		if result := adapter.challenge(t.Context(), target{fcmAndroid, deviceToken}, "fixture-attempt", "synthetic-enrollment-proof"); result.Outcome != accepted {
			t.Fatalf("outcome = %s", result.Outcome)
		}
		checkRequest(t, reply.request(t), googleHost, requestFixture{
			Body: json.RawMessage(`{"message":{"token":"synthetic-device-token","android":{"priority":"normal"},"data":{"axon_kind":"enrollment_challenge","attempt_id":"fixture-attempt","challenge":"synthetic-enrollment-proof"}}}`),
		})
	})

	for _, fixture := range fixtures.Responses {
		t.Run(fixture.Name, func(t *testing.T) {
			reply := fake.respond(fixture.Status, fixture.Body)
			device := target{apnsProduction, deviceToken}
			if fixture.Provider == "fcm" {
				device.provider = fcmAndroid
			}
			result, wire := submit(t, adapter.deliver, device, alert)
			want := providerFailure
			if fixture.Outcome == "sent" {
				want = accepted
			}
			if result.Outcome != want || result.InvalidatedAtMS != nil || reply.calls.Load() != 1 {
				t.Fatalf("unexpected Gorush verdict %s or provider call count %d", result.Outcome, reply.calls.Load())
			}
			if fixture.TimestampMS != nil && bytes.Contains(wire, []byte("invalidated_at_ms")) {
				t.Fatal("revisit Gorush compatibility: a structured timestamp reached the wire")
			}
		})
	}

	t.Run("Gorush APNs verdict has reason but no timestamp", func(t *testing.T) {
		fake.respond(http.StatusGone, `{"reason":"Unregistered","timestamp":2000}`)
		device := target{apnsProduction, deviceToken}
		n := notificationFor(device)
		n.Badge, n.PushType, n.Priority = new(int), "alert", "normal"
		raw, err := adapter.push(t.Context(), &n)
		if err != nil || raw == nil || len(raw.Logs) != 1 || raw.Logs[0].Error != "Unregistered" {
			t.Fatal("expected Gorush to return only the provider reason for HTTP 410")
		}
	})

	t.Run("FCM SDK replays a 503 despite zero Gorush retries", func(t *testing.T) {
		reply := &providerReply{status: http.StatusServiceUnavailable, recoverAfterFirst: true, requests: make(chan providerRequest, 8)}
		fake.reply.Store(reply)
		result, _ := submit(t, adapter.deliver, target{fcmAndroid, deviceToken}, alert)
		if result.Outcome != accepted || reply.calls.Load() != 2 {
			t.Fatalf("outcome = %s, provider calls = %d", result.Outcome, reply.calls.Load())
		}
	})

	for _, device := range []provider{apnsProduction, fcmAndroid} {
		t.Run(fmt.Sprintf("provider timeout/%d", device), func(t *testing.T) {
			reply := &providerReply{status: http.StatusOK, stall: true, requests: make(chan providerRequest, 8)}
			fake.reply.Store(reply)
			deadline := adapter.deadline
			adapter.deadline = 250 * time.Millisecond
			defer func() { adapter.deadline = deadline }()
			start := time.Now()
			result, wire := submit(t, adapter.deliver, target{device, deviceToken}, alert)
			if result.Outcome != temporaryFailure || reply.calls.Load() != 1 || time.Since(start) > 2*time.Second {
				t.Fatalf("timeout outcome = %s, provider calls = %d, elapsed = %s", result.Outcome, reply.calls.Load(), time.Since(start))
			}
			if bytes.Contains(wire, []byte(deviceToken)) {
				t.Fatal("timeout response included the device token")
			}
		})
	}

	t.Run("deadline includes waiting for a provider slot", func(t *testing.T) {
		for range cap(adapter.slots) {
			adapter.slots <- struct{}{}
		}
		defer func() {
			for range cap(adapter.slots) {
				<-adapter.slots
			}
		}()
		reply := fake.respond(http.StatusOK, "")
		ctx, cancel := context.WithTimeout(t.Context(), 25*time.Millisecond)
		defer cancel()
		result := adapter.deliver(ctx, target{apnsProduction, deviceToken}, alert)
		if result.Outcome != temporaryFailure || reply.calls.Load() != 0 {
			t.Fatal("the canceled send reached the provider")
		}
	})

	t.Run("provider and operation must agree", func(t *testing.T) {
		reply := fake.respond(http.StatusOK, "")
		result, _ := submit(t, adapter.deliver, target{fcmAndroid, deviceToken}, appleBadge)
		if result.Outcome != configurationFailure || reply.calls.Load() != 0 {
			t.Fatal("an APNs badge update reached FCM")
		}
	})

	t.Run("provider diagnostics stay private", func(t *testing.T) {
		for _, device := range []provider{apnsProduction, fcmAndroid} {
			secrets := []string{deviceToken, capability, providerCredential, alert.RoomID, "synthetic-enrollment-proof"}
			reflection := strings.Join(secrets, " ")
			body := fmt.Sprintf(`{"reason":%q}`, reflection)
			if device == fcmAndroid {
				body = fmt.Sprintf(`{"error":{"status":"PERMISSION_DENIED","message":%q}}`, reflection)
			}
			fake.respond(http.StatusForbidden, body)
			result, wire := submit(t, adapter.deliver, target{device, deviceToken}, alert)
			if result.Outcome != providerFailure {
				t.Fatalf("outcome = %s", result.Outcome)
			}
			for _, secret := range secrets {
				if bytes.Contains(wire, []byte(secret)) {
					t.Fatal("provider diagnostic leaked on the gateway wire")
				}
			}
		}
		if capturedLogs.Len() != 0 || logx.LogAccess.Out != io.Discard || logx.LogError.Out != io.Discard {
			t.Fatal("upstream logging remained enabled")
		}
	})

	t.Run("v1 can carry an exact APNs invalidation timestamp", func(t *testing.T) {
		// Use the same timestamp as the shared provider fixture. The stub tests
		// the gateway wire independently of Gorush losing this field.
		var millis int64
		for _, fixture := range fixtures.Responses {
			if fixture.TimestampMS != nil {
				millis = *fixture.TimestampMS
				break
			}
		}
		if millis <= 0 {
			t.Fatal("shared fixtures lack a positive invalidation timestamp")
		}
		result, wire := submit(t, func(context.Context, target, sendRequest) verdict {
			return verdict{Outcome: apnsUnregistered, InvalidatedAtMS: &millis}
		}, target{apnsProduction, deviceToken}, alert)
		if result.Outcome != apnsUnregistered || result.InvalidatedAtMS == nil || *result.InvalidatedAtMS != millis {
			t.Fatalf("the result lost the timestamp: %s", wire)
		}
	})
}

// The Firebase Admin Go SDK validates lowercase priorities. Compare every
// other field verbatim with the direct sender's REST fixture.
func fcmSDKFixture(t *testing.T, fixture requestFixture) requestFixture {
	t.Helper()
	var body struct {
		Message map[string]json.RawMessage `json:"message"`
	}
	var android map[string]json.RawMessage
	if json.Unmarshal(fixture.Body, &body) != nil || json.Unmarshal(body.Message["android"], &android) != nil {
		t.Fatal("invalid FCM request fixture")
	}
	switch string(android["priority"]) {
	case `"HIGH"`:
		android["priority"] = json.RawMessage(`"high"`)
	case `"NORMAL"`:
		android["priority"] = json.RawMessage(`"normal"`)
	default:
		t.Fatal("unknown FCM fixture priority")
	}
	var err error
	if body.Message["android"], err = json.Marshal(android); err != nil {
		t.Fatal(err)
	}
	if fixture.Body, err = json.Marshal(body); err != nil {
		t.Fatal(err)
	}
	return fixture
}

func checkRequest(t *testing.T, got providerRequest, host string, fixture requestFixture) {
	t.Helper()
	path := "/3/device/" + deviceToken
	if host == googleHost {
		path = "/v1/projects/example/messages:send"
		if got.headers.Get("Authorization") != "Bearer "+providerCredential {
			t.Fatal("fake FCM did not receive its provider credential")
		}
	}
	if got.host != host || got.path != path || got.method != "POST" || got.protocol != "HTTP/2.0" {
		t.Fatalf("unexpected provider request metadata: %s %s %s %s", got.method, got.host, got.path, got.protocol)
	}
	for _, name := range []string{"apns-topic", "apns-push-type", "apns-priority", "apns-collapse-id"} {
		if want := fixture.Headers[name]; got.headers.Get(name) != want {
			t.Fatalf("%s = %q, want %q", name, got.headers.Get(name), want)
		}
	}
	var actual, expected any
	if json.Unmarshal(got.body, &actual) != nil || json.Unmarshal(fixture.Body, &expected) != nil || !reflect.DeepEqual(actual, expected) {
		t.Fatalf("provider body differs from fixture\ngot  %s\nwant %s", got.body, fixture.Body)
	}
}

func submit(t *testing.T, deliver deliverPush, device target, request sendRequest) (sendResult, []byte) {
	t.Helper()
	handler := newSendHandler(func(_ context.Context, authorization, installationID, bindingID string) (target, bool) {
		return device, authorization == capability && installationID == request.InstallationID && bindingID == request.BindingID
	}, deliver)
	body, err := json.Marshal(request)
	if err != nil {
		t.Fatal(err)
	}
	r := httptest.NewRequestWithContext(t.Context(), http.MethodPost, sendPath, bytes.NewReader(body))
	r.Header.Set("Authorization", capability)
	w := httptest.NewRecorder()
	handler.ServeHTTP(w, r)
	var result sendResult
	if w.Code != http.StatusOK || json.Unmarshal(w.Body.Bytes(), &result) != nil ||
		result.BindingID != request.BindingID || result.Generation != request.Generation {
		t.Fatalf("unexpected v1 result: HTTP %d %s", w.Code, w.Body.Bytes())
	}
	return result, w.Body.Bytes()
}
