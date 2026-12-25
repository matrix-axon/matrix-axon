package prototype

import (
	"context"
	"log/slog"
	"net/http"
	"net/netip"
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
//
// A request that presents a capability or proof the gateway issued counts only
// against what it was issued for. Every other well-formed request counts
// against its source, so strangers can use up only each other's allowance.
type authority struct {
	store      *bindingStore
	challenge  sendChallenge
	clientAddr func(*http.Request) netip.Addr
	logger     *slog.Logger

	// Each endpoint counts separately, so forged sends cannot hold back a
	// first enrollment from the same source.
	sendSources, startSources, completeSources, revokeSources *sourceLimiter

	unverifiedStarts                                     *sourceLimiter
	unverifiedDeviceStarts                               *limiter
	verifiedStarts, verifiedDeviceStarts                 *limiter
	bindingSends, bindingRevocations, attemptCompletions *limiter
}

func newAuthority(store *bindingStore, challenge sendChallenge, clientAddr func(*http.Request) netip.Addr, logger *slog.Logger) *authority {
	limits, now := store.limits, store.now
	perSource := func(r rate) *sourceLimiter { return newSourceLimiter(r, limits, now) }
	return &authority{
		store: store, challenge: challenge, clientAddr: clientAddr, logger: logger,
		sendSources:            perSource(limits.sourceRequests),
		startSources:           perSource(limits.sourceRequests),
		completeSources:        perSource(limits.sourceRequests),
		revokeSources:          perSource(limits.sourceRequests),
		unverifiedStarts:       perSource(limits.unverifiedStarts),
		unverifiedDeviceStarts: newOpenLimiter(limits.deviceStarts, limits.openKeys, now),
		verifiedStarts:         newProvenLimiter(limits.verifiedStarts, now),
		verifiedDeviceStarts:   newProvenLimiter(limits.deviceStarts, now),
		bindingSends:           newProvenLimiter(limits.bindingSends, now),
		bindingRevocations:     newProvenLimiter(limits.provenWrites, now),
		attemptCompletions:     newProvenLimiter(limits.provenWrites, now),
	}
}

// newGatewayHandler mounts the whole private v1 interface.
func newGatewayHandler(a *authority, deliver deliverPush) http.Handler {
	mux := http.NewServeMux()
	mux.Handle("POST "+sendPath, newSendHandler(a.authorizeSend, deliver, a.logger))
	mux.HandleFunc("POST "+startPath, a.handleStart)
	mux.HandleFunc("POST "+completePath, a.handleComplete)
	mux.HandleFunc("POST "+revokePath, a.handleRevoke)
	return mux
}

func (a *authority) source(r *http.Request) source { return sourceOf(a.clientAddr(r)) }

// refuse answers a caller who proved nothing, unless its source is over the
// limit, in which case that is the answer.
func (a *authority) refuse(r *http.Request, sources *sourceLimiter, answer error) error {
	if err := sources.take(a.source(r)); err != nil {
		return err
	}
	return answer
}

func (a *authority) holdsCapability(r *http.Request, installationID, bindingID string) bool {
	return a.store.keys.authorizes(r.Header.Get("Authorization"), installationID, bindingID)
}

// authorizeSend is the durable resolver behind the send handler. It refuses a
// forged capability without reading the store.
func (a *authority) authorizeSend(r *http.Request, installationID, bindingID string) (target, error) {
	if !a.holdsCapability(r, installationID, bindingID) {
		return target{}, a.refuse(r, a.sendSources, errBindingUnavailable)
	}
	if err := a.bindingSends.take(bindingID); err != nil {
		return target{}, err
	}
	b, err := a.store.lookup(installationID, bindingID)
	if err != nil {
		return target{}, err
	}
	token, err := a.store.keys.openToken(bindingID, b.SealedToken)
	if err != nil {
		return target{}, err
	}
	return target{provider: b.Provider, token: token, recheck: func() error {
		_, err := a.store.lookup(installationID, bindingID)
		if err != nil {
			// The adapter answers with an outcome alone, so log a fault here.
			failed(a.logger, "send", err)
		}
		return err
	}}, nil
}

func (a *authority) handleStart(w http.ResponseWriter, r *http.Request) {
	const name = "enrollment_start"
	var request startRequest
	ok := decodeRequest(w, r, maxEnrollmentBytes, &request)
	device, valid := request.device()
	if !ok || !valid || !request.authorizationMatches(r.Header.Get("Authorization")) {
		http.Error(w, "invalid enrollment request", http.StatusBadRequest)
		return
	}
	result, err := a.start(r, attempt{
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

// admitStart applies the rate limits. Verified and unverified callers never
// share an allowance, so a stranger who learns a device token or an
// installation ID cannot use up a verified caller's. A first enrollment has no
// such protection: it shares the device's unverified allowance with anyone who
// knows the token, which also limits the challenges strangers can send it.
func (a *authority) admitStart(r *http.Request, request attempt) error {
	device := string(a.store.keys.deviceKey(request.device))
	if request.authorizer == "" {
		if err := a.refuse(r, a.startSources, nil); err != nil {
			return err
		}
		if err := a.unverifiedStarts.take(a.source(r)); err != nil {
			return err
		}
		return a.unverifiedDeviceStarts.take(device)
	}
	if !a.holdsCapability(r, request.installationID, request.authorizer) {
		return a.refuse(r, a.startSources, errBindingUnavailable)
	}
	b, err := a.store.lookup(request.installationID, request.authorizer)
	if err != nil {
		return a.refuse(r, a.startSources, err) // there is no live group to count against
	}
	if err := a.verifiedStarts.take(b.Group); err != nil {
		return err
	}
	return a.verifiedDeviceStarts.take(b.Group + " " + device)
}

func (a *authority) start(r *http.Request, request attempt) (startResult, error) {
	if err := a.admitStart(r, request); err != nil {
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
	result := a.challenge(r.Context(), request.device, request.attemptID, proof).Outcome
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
	issued, err := a.complete(r, attempt{
		installationID: request.InstallationID, attemptID: request.AttemptID, device: device,
	}, request.Challenge)
	if err != nil {
		if refuseLimited(w, a.logger, name, err) {
			return
		}
		result.Outcome = failed(a.logger, name, err).Outcome
	} else {
		result.BindingID, result.Capability, result.ExpiresAtMS = issued.bindingID, issued.capability, issued.expiresAtMS
	}
	respond(w, a.logger, name, result.Outcome, result)
}

// complete refuses a wrong proof without waiting for the store's writer.
func (a *authority) complete(r *http.Request, request attempt, proof string) (grant, error) {
	proven, err := a.store.proven(request, proof)
	if err != nil {
		return grant{}, err
	}
	if !proven {
		return grant{}, a.refuse(r, a.completeSources, errEnrollmentUnavailable)
	}
	if err := a.attemptCompletions.take(string(request.key())); err != nil {
		return grant{}, err
	}
	return a.store.complete(request, proof)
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
	if err := a.revoke(r, request); err != nil {
		if refuseLimited(w, a.logger, name, err) {
			return
		}
		result.Outcome = failed(a.logger, name, err).Outcome
	}
	respond(w, a.logger, name, result.Outcome, result)
}

func (a *authority) revoke(r *http.Request, request revokeRequest) error {
	if !a.holdsCapability(r, request.InstallationID, request.BindingID) {
		return a.refuse(r, a.revokeSources, errBindingUnavailable)
	}
	if err := a.bindingRevocations.take(request.BindingID); err != nil {
		return err
	}
	return a.store.revoke(request.InstallationID, request.BindingID)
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
