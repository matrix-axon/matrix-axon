package prototype

import (
	"bytes"
	"crypto/hmac"
	"encoding/binary"
	"encoding/json"
	"errors"
	"time"

	"go.etcd.io/bbolt"
)

var (
	// errBindingUnavailable means the store confirmed that the binding is
	// missing, expired, revoked or not the caller's. Every other lookup error
	// is a gateway fault and must not cause re-enrollment.
	errBindingUnavailable    = errors.New("binding unavailable")
	errEnrollmentUnavailable = errors.New("enrollment unavailable")
	errQuotaExceeded         = errors.New("installation quota exceeded")
	errCorruptRecord         = errors.New("a stored record could not be read")
)

const (
	storeFormat = "1"
	// Each write creates at most three expiry entries, so clearing this many
	// per write keeps up without making any one write long.
	sweepBatch = 100
)

var (
	metaBucket       = []byte("meta")        // format, store check, attempt counts
	enrollmentBucket = []byte("enrollments") // installation NUL attempt -> enrollment
	bindingBucket    = []byte("bindings")    // binding ID -> binding
	memberBucket     = []byte("members")     // group NUL device key -> live binding ID
	expiryBucket     = []byte("expiry")      // big-endian ms, record kind, record key
)

const (
	enrollmentKind byte = 'e'
	bindingKind    byte = 'b'
)

// enrollment is a stored attempt. It holds no device token or proof, only
// what is needed to recognize them again.
type enrollment struct {
	Group     string  `json:"group"`
	Verified  bool    `json:"verified"`
	DeviceKey []byte  `json:"device_key"`
	ProofHash []byte  `json:"proof_hash"`
	Challenge outcome `json:"challenge"`
	// Replaces is the binding the installation asked to supersede. Prior is
	// the group's binding for this same device when the attempt started. If
	// either has changed by completion, another attempt or a revocation won.
	Replaces    string `json:"replaces,omitempty"`
	Prior       string `json:"prior,omitempty"`
	BindingID   string `json:"binding_id,omitempty"` // set once completed
	ExpiresAtMS int64  `json:"expires_at_ms"`
}

// binding stays after revocation, without its token, so a retried revocation
// is still acknowledged. Expiry removes it.
type binding struct {
	InstallationID string   `json:"installation_id"`
	Group          string   `json:"group"`
	Provider       provider `json:"provider"`
	DeviceKey      []byte   `json:"device_key"`
	SealedToken    []byte   `json:"sealed_token,omitempty"`
	Revoked        bool     `json:"revoked,omitempty"`
	ExpiresAtMS    int64    `json:"expires_at_ms"`
}

func (b *binding) live(now time.Time) bool {
	return b != nil && !b.Revoked && now.UnixMilli() < b.ExpiresAtMS
}

// attempt is a validated enrollment request.
type attempt struct {
	installationID, attemptID string
	device                    target
	// authorizer is a binding whose capability the caller presented, or empty
	// for an installation the gateway cannot verify yet.
	authorizer string
	supersede  bool
}

func (a attempt) key() []byte { return []byte(a.installationID + "\x00" + a.attemptID) }

type grant struct {
	bindingID, capability string
	expiresAtMS           int64
}

// bindingStore is the durable enrollment state. bbolt runs one write
// transaction at a time, which serializes every check-and-change below, and
// syncs each to disk before returning.
type bindingStore struct {
	db     *bbolt.DB
	keys   *keyring
	limits limits
	now    func() time.Time
}

func openBindingStore(path string, keys *keyring, limits limits, now func() time.Time) (*bindingStore, error) {
	db, err := bbolt.Open(path, 0o600, &bbolt.Options{Timeout: time.Second})
	if err != nil {
		return nil, err
	}
	err = db.Update(func(tx *bbolt.Tx) error {
		for _, name := range [][]byte{metaBucket, enrollmentBucket, bindingBucket, memberBucket, expiryBucket} {
			if _, err := tx.CreateBucketIfNotExists(name); err != nil {
				return err
			}
		}
		meta := tx.Bucket(metaBucket)
		format := meta.Get([]byte("format"))
		if format == nil {
			if err := meta.Put([]byte("store_check"), keys.storeCheck); err != nil {
				return err
			}
			return meta.Put([]byte("format"), []byte(storeFormat))
		}
		if string(format) != storeFormat {
			return errors.New("the binding store has an unsupported format")
		}
		// With the wrong key every capability would look forged, and every
		// installation would be told to re-enroll.
		if !hmac.Equal(meta.Get([]byte("store_check")), keys.storeCheck) {
			return errors.New("the binding store was created with a different master key")
		}
		return nil
	})
	if err != nil {
		_ = db.Close()
		return nil, err
	}
	return &bindingStore{db: db, keys: keys, limits: limits, now: now}, nil
}

func (s *bindingStore) close() error { return s.db.Close() }

// lookup returns a live binding owned by the installation.
func (s *bindingStore) lookup(installationID, bindingID string) (*binding, error) {
	var found *binding
	err := s.db.View(func(tx *bbolt.Tx) error {
		b, err := getRecord[binding](tx, bindingBucket, []byte(bindingID))
		if err != nil {
			return err
		}
		if !b.live(s.now()) || b.InstallationID != installationID {
			return errBindingUnavailable
		}
		found = b
		return nil
	})
	return found, err
}

// begin records a pending attempt before its challenge is sent. A repeated
// start finds the first record and reports created as false.
func (s *bindingStore) begin(a attempt, proof string) (record enrollment, created bool, err error) {
	device := s.keys.deviceKey(a.device)
	err = s.update(func(tx *bbolt.Tx, now time.Time) error {
		existing, err := liveEnrollment(tx, a.key(), now)
		if err != nil {
			return err
		}
		if existing != nil {
			if existing.Verified != (a.authorizer != "") || !hmac.Equal(existing.DeviceKey, device) {
				return errEnrollmentUnavailable
			}
			record = *existing
			return nil
		}

		record = enrollment{
			DeviceKey: device,
			ProofHash: proofHash(proof),
			// Stands until the provider answers, including across a crash.
			Challenge:   temporaryFailure,
			ExpiresAtMS: now.Add(s.limits.challengeLifetime).UnixMilli(),
		}
		pool := s.limits.pendingUnverified
		if a.authorizer == "" {
			// An installation ID is public, so claiming one gives no access to
			// the group, quota or bindings its owner already has.
			record.Group = randomID(16)
		} else {
			b, err := getRecord[binding](tx, bindingBucket, []byte(a.authorizer))
			if err != nil {
				return err
			}
			if !b.live(now) || b.InstallationID != a.installationID {
				return errBindingUnavailable
			}
			record.Group, record.Verified, pool = b.Group, true, s.limits.pendingVerified
			if a.supersede {
				record.Replaces = a.authorizer
			}
		}
		members, err := groupMembers(tx, record.Group, now)
		if err != nil {
			return err
		}
		record.Prior = members[string(device)]
		if s.overQuota(members, &record) {
			return errQuotaExceeded
		}
		if attemptCount(tx, record.Verified) >= uint64(pool) {
			return rateLimited{s.limits.challengeLifetime}
		}
		created = true
		return putEnrollment(tx, a.key(), nil, &record)
	})
	return record, created, err
}

// challenged records the provider's answer for a challenge. The device can
// complete, or the attempt can expire and be started again, before the answer
// arrives, so a late answer changes only the pending attempt it belongs to.
func (s *bindingStore) challenged(a attempt, proof string, result outcome) error {
	return s.update(func(tx *bbolt.Tx, now time.Time) error {
		e, err := liveEnrollment(tx, a.key(), now)
		if err != nil || e == nil || e.BindingID != "" || !hmac.Equal(e.ProofHash, proofHash(proof)) {
			return err
		}
		if result.rejectsChallenge() {
			return putEnrollment(tx, a.key(), e, nil)
		}
		changed := *e
		changed.Challenge = result
		return putEnrollment(tx, a.key(), e, &changed)
	})
}

// complete exchanges a proof for its one binding. Repeating it recovers the
// same binding while that binding is live.
func (s *bindingStore) complete(a attempt, proof string) (grant, error) {
	var issued grant
	device := s.keys.deviceKey(a.device)
	err := s.update(func(tx *bbolt.Tx, now time.Time) error {
		e, err := liveEnrollment(tx, a.key(), now)
		if err != nil {
			return err
		}
		if e == nil || !hmac.Equal(e.DeviceKey, device) || !hmac.Equal(e.ProofHash, proofHash(proof)) {
			return errEnrollmentUnavailable
		}
		if e.BindingID != "" {
			b, err := getRecord[binding](tx, bindingBucket, []byte(e.BindingID))
			if err != nil {
				return err
			}
			if !b.live(now) {
				return errEnrollmentUnavailable
			}
			issued = s.grant(a.installationID, e.BindingID, b)
			return nil
		}

		members, err := groupMembers(tx, e.Group, now)
		if err != nil {
			return err
		}
		if members[string(device)] != e.Prior {
			return errEnrollmentUnavailable
		}
		if e.Replaces != "" {
			b, err := getRecord[binding](tx, bindingBucket, []byte(e.Replaces))
			if err != nil {
				return err
			}
			if !b.live(now) {
				return errEnrollmentUnavailable
			}
		}
		// Another attempt may have used the last slot since this one started.
		if s.overQuota(members, e) {
			return errQuotaExceeded
		}
		for _, id := range []string{e.Replaces, e.Prior} { // either can be empty, or both the same
			if err := revokeBinding(tx, id); err != nil {
				return err
			}
		}

		id := randomID(16)
		b := &binding{
			InstallationID: a.installationID,
			Group:          e.Group,
			Provider:       a.device.provider,
			DeviceKey:      device,
			SealedToken:    s.keys.sealToken(id, a.device.token),
			ExpiresAtMS:    now.Add(s.limits.bindingLifetime).UnixMilli(),
		}
		if err := putRecord(tx, bindingBucket, []byte(id), b); err != nil {
			return err
		}
		if err := tx.Bucket(expiryBucket).Put(expiryKey(b.ExpiresAtMS, bindingKind, []byte(id)), nil); err != nil {
			return err
		}
		if err := tx.Bucket(memberBucket).Put(memberKey(b.Group, b.DeviceKey), []byte(id)); err != nil {
			return err
		}
		completed := *e
		completed.BindingID = id
		completed.ExpiresAtMS = now.Add(s.limits.replayWindow).UnixMilli()
		issued = s.grant(a.installationID, id, b)
		return putEnrollment(tx, a.key(), e, &completed)
	})
	return issued, err
}

// revoke is idempotent until the binding expires.
func (s *bindingStore) revoke(installationID, bindingID string) error {
	return s.update(func(tx *bbolt.Tx, now time.Time) error {
		b, err := getRecord[binding](tx, bindingBucket, []byte(bindingID))
		if err != nil {
			return err
		}
		if b == nil || b.InstallationID != installationID || now.UnixMilli() >= b.ExpiresAtMS {
			return errBindingUnavailable
		}
		return revokeBinding(tx, bindingID)
	})
}

func (s *bindingStore) grant(installationID, bindingID string, b *binding) grant {
	return grant{bindingID, s.keys.capability(installationID, bindingID), b.ExpiresAtMS}
}

func (s *bindingStore) overQuota(members map[string]string, e *enrollment) bool {
	remaining := 0
	for _, id := range members {
		if id != e.Replaces && id != e.Prior {
			remaining++
		}
	}
	return remaining >= s.limits.bindingsPerInstallation
}

func (s *bindingStore) update(change func(*bbolt.Tx, time.Time) error) error {
	return s.db.Update(func(tx *bbolt.Tx) error {
		now := s.now()
		if err := sweep(tx, now); err != nil {
			return err
		}
		return change(tx, now)
	})
}

func sweep(tx *bbolt.Tx, now time.Time) error {
	var expired [][]byte
	cursor := tx.Bucket(expiryBucket).Cursor()
	for k, _ := cursor.First(); k != nil && len(expired) < sweepBatch; k, _ = cursor.Next() {
		if int64(binary.BigEndian.Uint64(k)) > now.UnixMilli() {
			break
		}
		expired = append(expired, bytes.Clone(k))
	}
	for _, k := range expired {
		err := removeExpired(tx, k)
		if errors.Is(err, errCorruptRecord) {
			// Dropping it keeps one bad record from failing every later write.
			err = dropExpired(tx, k)
		}
		if err != nil {
			return err
		}
	}
	return nil
}

func dropExpired(tx *bbolt.Tx, k []byte) error {
	bucket := bindingBucket
	if k[8] == enrollmentKind {
		bucket = enrollmentBucket
	}
	if err := tx.Bucket(bucket).Delete(k[9:]); err != nil {
		return err
	}
	return tx.Bucket(expiryBucket).Delete(k)
}

func removeExpired(tx *bbolt.Tx, k []byte) error {
	kind, key := k[8], k[9:]
	if kind == enrollmentKind {
		e, err := getRecord[enrollment](tx, enrollmentBucket, key)
		if err != nil || e == nil {
			return err
		}
		return putEnrollment(tx, key, e, nil)
	}
	b, err := getRecord[binding](tx, bindingBucket, key)
	if err != nil {
		return err
	}
	if b != nil && !b.Revoked {
		if err := removeMember(tx, string(key), b); err != nil {
			return err
		}
	}
	return dropExpired(tx, k)
}

func revokeBinding(tx *bbolt.Tx, id string) error {
	b, err := getRecord[binding](tx, bindingBucket, []byte(id))
	if err != nil || b == nil || b.Revoked {
		return err
	}
	if err := removeMember(tx, id, b); err != nil {
		return err
	}
	b.Revoked, b.SealedToken = true, nil
	return putRecord(tx, bindingBucket, []byte(id), b)
}

func removeMember(tx *bbolt.Tx, id string, b *binding) error {
	members, key := tx.Bucket(memberBucket), memberKey(b.Group, b.DeviceKey)
	if string(members.Get(key)) != id {
		return nil // a newer binding for the same device owns the entry
	}
	return members.Delete(key)
}

// groupMembers maps the device keys of a group's live bindings to their IDs.
func groupMembers(tx *bbolt.Tx, group string, now time.Time) (map[string]string, error) {
	members := make(map[string]string)
	prefix := memberKey(group, nil)
	cursor := tx.Bucket(memberBucket).Cursor()
	for k, id := cursor.Seek(prefix); bytes.HasPrefix(k, prefix); k, id = cursor.Next() {
		b, err := getRecord[binding](tx, bindingBucket, id)
		if err != nil {
			return nil, err
		}
		if b.live(now) {
			members[string(k[len(prefix):])] = string(id)
		}
	}
	return members, nil
}

func liveEnrollment(tx *bbolt.Tx, key []byte, now time.Time) (*enrollment, error) {
	e, err := getRecord[enrollment](tx, enrollmentBucket, key)
	if err != nil || e == nil {
		return nil, err
	}
	if now.UnixMilli() >= e.ExpiresAtMS {
		// The sweep has a backlog. Remove it here so the key can be reused.
		return nil, putEnrollment(tx, key, e, nil)
	}
	return e, nil
}

// putEnrollment replaces old with changed, where nil means absent, and keeps
// the expiry index and the attempt counts in step.
func putEnrollment(tx *bbolt.Tx, key []byte, old, changed *enrollment) error {
	if old != nil {
		if err := tx.Bucket(expiryBucket).Delete(expiryKey(old.ExpiresAtMS, enrollmentKind, key)); err != nil {
			return err
		}
		if err := addAttempts(tx, old.Verified, -1); err != nil {
			return err
		}
	}
	if changed == nil {
		return tx.Bucket(enrollmentBucket).Delete(key)
	}
	if err := tx.Bucket(expiryBucket).Put(expiryKey(changed.ExpiresAtMS, enrollmentKind, key), nil); err != nil {
		return err
	}
	if err := addAttempts(tx, changed.Verified, 1); err != nil {
		return err
	}
	return putRecord(tx, enrollmentBucket, key, changed)
}

func attemptCountKey(verified bool) []byte {
	if verified {
		return []byte("verified_attempts")
	}
	return []byte("unverified_attempts")
}

func attemptCount(tx *bbolt.Tx, verified bool) uint64 {
	raw := tx.Bucket(metaBucket).Get(attemptCountKey(verified))
	if len(raw) != 8 {
		return 0
	}
	return binary.BigEndian.Uint64(raw)
}

func addAttempts(tx *bbolt.Tx, verified bool, delta int) error {
	count := int64(attemptCount(tx, verified)) + int64(delta)
	return tx.Bucket(metaBucket).Put(attemptCountKey(verified), binary.BigEndian.AppendUint64(nil, uint64(max(count, 0))))
}

func expiryKey(expiresAtMS int64, kind byte, key []byte) []byte {
	return append(append(binary.BigEndian.AppendUint64(nil, uint64(expiresAtMS)), kind), key...)
}

func memberKey(group string, deviceKey []byte) []byte {
	return append([]byte(group+"\x00"), deviceKey...)
}

// getRecord returns nil if the key is absent. A decoding error could quote the
// record, so it is replaced.
func getRecord[T any](tx *bbolt.Tx, bucket, key []byte) (*T, error) {
	raw := tx.Bucket(bucket).Get(key)
	if raw == nil {
		return nil, nil
	}
	record := new(T)
	if json.Unmarshal(raw, record) != nil {
		return nil, errCorruptRecord
	}
	return record, nil
}

func putRecord(tx *bbolt.Tx, bucket, key []byte, record any) error {
	raw, err := json.Marshal(record)
	if err != nil {
		return errCorruptRecord
	}
	return tx.Bucket(bucket).Put(key, raw)
}
