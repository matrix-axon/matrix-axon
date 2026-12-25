package prototype

import (
	"context"
	"log/slog"
	"net/http"
	"strings"
	"unicode"
)

const (
	startPath    = "/v1/enrollments/start"
	completePath = "/v1/enrollments/complete"
	revokePath   = "/v1/revoke"

	// A device token alone can be 4 KiB, more when escaped as JSON.
	maxEnrollmentBytes = 16 * 1024
	maxTokenBytes      = 4096
)

// deviceFields name the device an attempt is for. The caller repeats them at
// completion, so a proof cannot be spent on another device.
type deviceFields struct {
	InstallationID string `json:"installation_id"`
	AttemptID      string `json:"attempt_id"`
	Provider       string `json:"provider"`
	Environment    string `json:"environment,omitempty"`
	DeviceToken    string `json:"device_token"`
}

type startRequest struct {
	deviceFields
	// AuthorizingBindingID is any live binding of the same installation, with
	// its capability in the Authorization header.
	AuthorizingBindingID string `json:"authorizing_binding_id,omitempty"`
	// Supersede revokes the authorizing binding when this attempt completes.
	Supersede bool `json:"supersede,omitempty"`
}

type startResult struct {
	AttemptID   string  `json:"attempt_id"`
	Outcome     outcome `json:"outcome"`
	ExpiresAtMS int64   `json:"expires_at_ms,omitempty"`
}

type completeRequest struct {
	deviceFields
	Challenge string `json:"challenge"`
}

type completeResult struct {
	AttemptID   string  `json:"attempt_id"`
	Outcome     outcome `json:"outcome"`
	BindingID   string  `json:"binding_id,omitempty"`
	Capability  string  `json:"capability,omitempty"`
	ExpiresAtMS int64   `json:"expires_at_ms,omitempty"`
}

type revokeRequest struct {
	InstallationID string `json:"installation_id"`
	BindingID      string `json:"binding_id"`
}

type revokeResult struct {
	BindingID string  `json:"binding_id"`
	Outcome   outcome `json:"outcome"`
}

type sendChallenge func(ctx context.Context, device target, attempt, proof string) verdict

// authority issues, checks and revokes bindings. Rate counts are in memory and
// start over with the process. Attempts and bindings are durable.
type authority struct {
	store     *bindingStore
	challenge sendChallenge
	logger    *slog.Logger

	unverifiedStarts, verifiedStarts, deviceStarts, bindingSends *limiter
}

func newAuthority(store *bindingStore, challenge sendChallenge, logger *slog.Logger) *authority {
	limits, now := store.limits, store.now
	return &authority{
		store: store, challenge: challenge, logger: logger,
		unverifiedStarts: newLimiter(limits.unverifiedStarts, now),
		verifiedStarts:   newLimiter(limits.verifiedStarts, now),
		deviceStarts:     newLimiter(limits.deviceStarts, now),
		bindingSends:     newLimiter(limits.bindingSends, now),
	}
}

// newGatewayHandler mounts the whole private v1 interface. Each endpoint has
// its own count per source, so a burst of sends cannot hold back a revocation.
func newGatewayHandler(a *authority, deliver deliverPush, source func(*http.Request) string) http.Handler {
	mux := http.NewServeMux()
	mount := func(path, name string, next http.Handler) {
		perSource := newLimiter(a.store.limits.sourceRequests, a.store.now)
		mux.HandleFunc("POST "+path, func(w http.ResponseWriter, r *http.Request) {
			if refuseLimited(w, a.logger, name, perSource.take(source(r))) {
				return
			}
			next.ServeHTTP(w, r)
		})
	}
	mount(sendPath, "send", newSendHandler(a.authorizeSend, deliver, a.logger))
	mount(startPath, "enrollment_start", a.startHandler(source))
	mount(completePath, "enrollment_complete", http.HandlerFunc(a.handleComplete))
	mount(revokePath, "revoke", http.HandlerFunc(a.handleRevoke))
	return mux
}

// authorizeSend is the durable resolver behind the send handler. Only a caller
// holding the capability can spend the binding's allowance.
func (a *authority) authorizeSend(_ context.Context, authorization, installationID, bindingID string) (target, error) {
	b, err := a.authorized(authorization, installationID, bindingID)
	if err != nil {
		return target{}, err
	}
	token, err := a.store.keys.openToken(bindingID, b.SealedToken)
	if err != nil {
		return target{}, err
	}
	if err := a.bindingSends.take(bindingID); err != nil {
		return target{}, err
	}
	return target{provider: b.Provider, token: token, recheck: func() error {
		_, err := a.store.lookup(installationID, bindingID)
		return err
	}}, nil
}

// authorized refuses a forged capability without reading the store.
func (a *authority) authorized(authorization, installationID, bindingID string) (*binding, error) {
	if !a.store.keys.authorizes(authorization, installationID, bindingID) {
		return nil, errBindingUnavailable
	}
	return a.store.lookup(installationID, bindingID)
}

func (a *authority) startHandler(source func(*http.Request) string) http.HandlerFunc {
	const name = "enrollment_start"
	return func(w http.ResponseWriter, r *http.Request) {
		var request startRequest
		ok := decodeRequest(w, r, maxEnrollmentBytes, &request)
		device, valid := request.device()
		authorization := r.Header.Get("Authorization")
		if !ok || !valid || !request.authorizationMatches(authorization) {
			http.Error(w, "invalid enrollment request", http.StatusBadRequest)
			return
		}
		result, err := a.start(r.Context(), source(r), authorization, attempt{
			installationID: request.InstallationID, attemptID: request.AttemptID, device: device,
			authorizer: request.AuthorizingBindingID, supersede: request.Supersede,
		})
		if err != nil {
			if refuseLimited(w, a.logger, name, err) {
				return
			}
			result = startResult{Outcome: failed(a.logger, name, err).Outcome}
		}
		result.AttemptID = request.AttemptID
		respond(w, a.logger, name, result.Outcome, result)
	}
}

func (a *authority) start(ctx context.Context, source, authorization string, request attempt) (startResult, error) {
	// Verified and unverified callers never share an allowance. A stranger who
	// learns a device token or an installation ID cannot use up the owner's.
	pool := "unverified "
	if request.authorizer == "" {
		if err := a.unverifiedStarts.take(source); err != nil {
			return startResult{}, err
		}
	} else {
		b, err := a.authorized(authorization, request.installationID, request.authorizer)
		if err != nil {
			return startResult{}, err
		}
		if err := a.verifiedStarts.take(b.Group); err != nil {
			return startResult{}, err
		}
		pool = b.Group + " "
	}
	if err := a.deviceStarts.take(pool + string(a.store.keys.deviceKey(request.device))); err != nil {
		return startResult{}, err
	}

	proof := randomID(32)
	record, created, err := a.store.begin(request, proof)
	if err != nil {
		return startResult{}, err
	}
	if !created {
		return startResult{Outcome: record.Challenge, ExpiresAtMS: record.ExpiresAtMS}, nil
	}
	result := a.challenge(ctx, request.device, request.attemptID, proof).Outcome
	if err := a.store.challenged(request, proof, result); err != nil {
		// The attempt keeps its first outcome and still expires on time.
		a.logger.Error("gateway fault", "operation", "enrollment_start", "error", err.Error())
	}
	if result.rejectsChallenge() {
		return startResult{Outcome: result}, nil
	}
	return startResult{Outcome: result, ExpiresAtMS: record.ExpiresAtMS}, nil
}

func (a *authority) handleComplete(w http.ResponseWriter, r *http.Request) {
	const name = "enrollment_complete"
	var request completeRequest
	ok := decodeRequest(w, r, maxEnrollmentBytes, &request)
	device, valid := request.device()
	if !ok || !valid || !validField(request.Challenge, 128) {
		http.Error(w, "invalid enrollment request", http.StatusBadRequest)
		return
	}
	result := completeResult{AttemptID: request.AttemptID, Outcome: enrolled}
	issued, err := a.store.complete(attempt{
		installationID: request.InstallationID, attemptID: request.AttemptID, device: device,
	}, request.Challenge)
	if err != nil {
		result.Outcome = failed(a.logger, name, err).Outcome
	} else {
		result.BindingID, result.Capability, result.ExpiresAtMS = issued.bindingID, issued.capability, issued.expiresAtMS
	}
	respond(w, a.logger, name, result.Outcome, result)
}

func (a *authority) handleRevoke(w http.ResponseWriter, r *http.Request) {
	const name = "revoke"
	var request revokeRequest
	if !decodeRequest(w, r, maxRequestBytes, &request) ||
		!validField(request.InstallationID, 128) || !validField(request.BindingID, 128) {
		http.Error(w, "invalid revocation request", http.StatusBadRequest)
		return
	}
	result := revokeResult{BindingID: request.BindingID, Outcome: revoked}
	err := errBindingUnavailable
	if a.store.keys.authorizes(r.Header.Get("Authorization"), request.InstallationID, request.BindingID) {
		err = a.store.revoke(request.InstallationID, request.BindingID)
	}
	if err != nil {
		result.Outcome = failed(a.logger, name, err).Outcome
	}
	respond(w, a.logger, name, result.Outcome, result)
}

// authorizationMatches rejects a half-supplied authorization, which would
// otherwise fall back silently to an unverified enrollment.
func (r startRequest) authorizationMatches(authorization string) bool {
	if r.AuthorizingBindingID == "" {
		return authorization == "" && !r.Supersede
	}
	return authorization != "" && validField(r.AuthorizingBindingID, 128)
}

func (f deviceFields) device() (target, bool) {
	if !validField(f.InstallationID, 128) || !validField(f.AttemptID, 128) || !validField(f.DeviceToken, maxTokenBytes) {
		return target{}, false
	}
	switch {
	case f.Provider == "apns" && f.Environment == "production":
		return appleTarget(apnsProduction, f.DeviceToken)
	case f.Provider == "apns" && f.Environment == "sandbox":
		return appleTarget(apnsSandbox, f.DeviceToken)
	case f.Provider == "fcm" && f.Environment == "":
		spaced := strings.IndexFunc(f.DeviceToken, unicode.IsSpace) >= 0
		return target{provider: fcmAndroid, token: f.DeviceToken}, !spaced
	default:
		return target{}, false
	}
}

// appleTarget accepts only hex, because the token becomes part of the provider
// request path. Case is folded so one device cannot pose as several.
func appleTarget(environment provider, token string) (target, bool) {
	notHex := func(c rune) bool { return !strings.ContainsRune("0123456789abcdefABCDEF", c) }
	return target{provider: environment, token: strings.ToLower(token)}, strings.IndexFunc(token, notHex) < 0
}
