package prototype

import (
	"bytes"
	"crypto/hmac"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"time"

	"go.etcd.io/bbolt"
)

var (
	// errBindingUnavailable means the store confirmed that the binding is
	// missing, expired, revoked or not the caller's. Every other lookup error
	// is a gateway fault and must not cause re-enrollment.
	errBindingUnavailable    = errors.New("binding unavailable")
	errEnrollmentUnavailable = errors.New("enrollment unavailable")
	errQuotaExceeded         = errors.New("binding quota exceeded")
	errCorruptRecord         = errors.New("a stored record could not be read")
)

const (
	storeFormat = "1"
	sweepBatch  = 100 // expired records removed per transaction
)

var (
	metaBucket       = []byte("meta")        // format, store check
	enrollmentBucket = []byte("enrollments") // installation NUL attempt -> enrollment
	bindingBucket    = []byte("bindings")    // binding ID -> binding
	memberBucket     = []byte("members")     // group NUL device key -> latest binding ID, or its tombstone
	deviceBucket     = []byte("devices")     // device key, binding ID -> nothing, for unrevoked bindings
	countBucket      = []byte("counts")      // unverified, verified, or verified NUL group -> pending attempts
	expiryBucket     = []byte("expiry")      // big-endian ms, record kind, record key -> count a pending attempt is in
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
	// Authorizer is the binding whose capability started a verified attempt,
	// and Supersede says that completion replaces it. Prior is the group's
	// member entry for this same device when the attempt started. If either
	// has changed by completion, another attempt or a revocation won.
	Authorizer  string `json:"authorizer,omitempty"`
	Supersede   bool   `json:"supersede,omitempty"`
	Prior       string `json:"prior,omitempty"`
	BindingID   string `json:"binding_id,omitempty"` // set once completed
	ExpiresAtMS int64  `json:"expires_at_ms"`
}

// pool names the count the attempt is in, or is nil once it has completed. A
// completed attempt stays only so that its proof can recover the binding.
func (e *enrollment) pool() []byte {
	switch {
	case e.BindingID != "":
		return nil
	case e.Verified:
		return groupCount(e.Group)
	default:
		return unverifiedCount
	}
}

// replaces is the binding the installation asked to supersede, or empty.
func (e *enrollment) replaces() string {
	if e.Supersede {
		return e.Authorizer
	}
	return ""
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

// createBindingStore makes a new store and refuses to touch an existing file.
func createBindingStore(path string, keys *keyring, limits limits, now func() time.Time) (*bindingStore, error) {
	return bindingStoreAt(path, os.O_CREATE|os.O_EXCL, func(tx *bbolt.Tx) error {
		for _, name := range [][]byte{metaBucket, enrollmentBucket, bindingBucket, memberBucket, deviceBucket, countBucket, expiryBucket} {
			if _, err := tx.CreateBucket(name); err != nil {
				return err
			}
		}
		meta := tx.Bucket(metaBucket)
		if err := meta.Put([]byte("store_check"), keys.storeCheck); err != nil {
			return err
		}
		return meta.Put([]byte("format"), []byte(storeFormat))
	}, keys, limits, now)
}

// openBindingStore opens an existing store. It never creates one, because an
// unmounted volume or a wrong path would then look like an empty store, and
// every installation would be told to re-enroll.
func openBindingStore(path string, keys *keyring, limits limits, now func() time.Time) (*bindingStore, error) {
	return bindingStoreAt(path, 0, func(tx *bbolt.Tx) error {
		meta := tx.Bucket(metaBucket)
		if meta == nil {
			return errors.New("the file is not a binding store")
		}
		if string(meta.Get([]byte("format"))) != storeFormat {
			return errors.New("the binding store has an unsupported format")
		}
		// With the wrong key every capability would look forged, and every
		// installation would be told to re-enroll.
		if !hmac.Equal(meta.Get([]byte("store_check")), keys.storeCheck) {
			return errors.New("the binding store was created with a different master key")
		}
		return nil
	}, keys, limits, now)
}

func bindingStoreAt(path string, create int, prepare func(*bbolt.Tx) error, keys *keyring, limits limits, now func() time.Time) (*bindingStore, error) {
	db, err := bbolt.Open(path, 0o600, &bbolt.Options{
		Timeout: time.Second,
		// bbolt always asks to create the file.
		OpenFile: func(name string, flag int, mode fs.FileMode) (*os.File, error) {
			return os.OpenFile(name, flag&^os.O_CREATE|create, mode)
		},
	})
	if err != nil {
		return nil, err
	}
	if err := db.Update(prepare); err != nil {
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
			// Answering a changed request with the first attempt would hide that
			// the change was ignored.
			if existing.Authorizer != a.authorizer || existing.Supersede != a.supersede || !hmac.Equal(existing.DeviceKey, device) {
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
			record.Group, record.Verified = b.Group, true
			record.Authorizer, record.Supersede = a.authorizer, a.supersede
		}
		members, err := groupMembers(tx, record.Group, now)
		if err != nil {
			return err
		}
		record.Prior = memberEntry(tx, record.Group, device)
		if s.overQuota(members, &record) {
			return errQuotaExceeded
		}
		if s.poolFull(tx, record.pool()) {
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

// proven reports whether the caller presented a live attempt's proof.
func (s *bindingStore) proven(a attempt, proof string) (proven bool, err error) {
	err = s.db.View(func(tx *bbolt.Tx) error {
		e, err := getRecord[enrollment](tx, enrollmentBucket, a.key())
		proven = err == nil && e != nil && s.now().UnixMilli() < e.ExpiresAtMS && s.matches(e, a, proof)
		return err
	})
	return proven, err
}

func (s *bindingStore) matches(e *enrollment, a attempt, proof string) bool {
	return hmac.Equal(e.DeviceKey, s.keys.deviceKey(a.device)) && hmac.Equal(e.ProofHash, proofHash(proof))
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
		if e == nil || !s.matches(e, a, proof) {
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
		if memberEntry(tx, e.Group, device) != e.Prior {
			return errEnrollmentUnavailable
		}
		if e.Verified {
			b, err := getRecord[binding](tx, bindingBucket, []byte(e.Authorizer))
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
		// Either can name no binding, or both the same one.
		for _, id := range []string{e.replaces(), e.Prior} {
			if err := revokeBinding(tx, id); err != nil {
				return err
			}
		}
		// Only the device's holder gets this far, so a stranger can neither use
		// up a device's bindings nor learn how many it has.
		if deviceBindings(tx, device, now) >= s.limits.bindingsPerDevice {
			return errQuotaExceeded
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
		if err := tx.Bucket(deviceBucket).Put(deviceEntry(b.DeviceKey, id), nil); err != nil {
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
		if id != e.replaces() && id != e.Prior {
			remaining++
		}
	}
	return remaining >= s.limits.bindingsPerInstallation
}

// poolFull applies the limits on pending attempts.
func (s *bindingStore) poolFull(tx *bbolt.Tx, pool []byte) bool {
	if bytes.Equal(pool, unverifiedCount) {
		return attemptCount(tx, pool) >= s.limits.pendingUnverified
	}
	return attemptCount(tx, verifiedCount) >= s.limits.pendingVerified ||
		attemptCount(tx, pool) >= s.limits.pendingPerInstallation
}

func (s *bindingStore) update(change func(*bbolt.Tx, time.Time) error) error {
	if err := s.sweep(); err != nil {
		return err
	}
	return s.db.Update(func(tx *bbolt.Tx) error { return change(tx, s.now()) })
}

// sweep removes every expired record. It commits before the change that called
// it, so refusing that change cannot bring the records back. Batches let other
// writers in between.
func (s *bindingStore) sweep() error {
	now := s.now()
	for {
		due := false
		if err := s.db.View(func(tx *bbolt.Tx) error {
			due = len(expiredKeys(tx, now, 1)) > 0
			return nil
		}); err != nil || !due {
			return err
		}
		if err := s.db.Update(func(tx *bbolt.Tx) error {
			for _, k := range expiredKeys(tx, now, sweepBatch) {
				if err := removeExpired(tx, k); err != nil {
					return err
				}
			}
			return nil
		}); err != nil {
			return err
		}
	}
}

func expiredKeys(tx *bbolt.Tx, now time.Time, most int) [][]byte {
	var expired [][]byte
	cursor := tx.Bucket(expiryBucket).Cursor()
	for k, _ := cursor.First(); k != nil && len(expired) < most; k, _ = cursor.Next() {
		if int64(binary.BigEndian.Uint64(k)) > now.UnixMilli() {
			break
		}
		expired = append(expired, bytes.Clone(k))
	}
	return expired
}

// removeExpired also drops a corrupt record, so that one cannot fail every
// later write.
func removeExpired(tx *bbolt.Tx, k []byte) error {
	index, kind, key := tx.Bucket(expiryBucket), k[8], k[9:]
	bucket := bindingBucket
	if kind == enrollmentKind {
		bucket = enrollmentBucket
		// The index names the pool, so even a corrupt attempt gives back its
		// place in it.
		if err := addAttempts(tx, bytes.Clone(index.Get(k)), -1); err != nil {
			return err
		}
	} else if b, err := getRecord[binding](tx, bindingBucket, key); err == nil && b != nil {
		if err := removeMember(tx, string(key), b, nil); err != nil {
			return err
		}
	}
	if err := tx.Bucket(bucket).Delete(key); err != nil {
		return err
	}
	return index.Delete(k)
}

func revokeBinding(tx *bbolt.Tx, id string) error {
	b, err := getRecord[binding](tx, bindingBucket, []byte(id))
	if err != nil || b == nil || b.Revoked {
		return err
	}
	if err := removeMember(tx, id, b, tombstone(id)); err != nil {
		return err
	}
	b.Revoked, b.SealedToken = true, nil
	return putRecord(tx, bindingBucket, []byte(id), b)
}

// tombstone marks a device whose latest binding was revoked. It stays until
// that binding would have expired. An attempt older than the binding is long
// gone by then, so it can never mistake the device for one that had none.
func tombstone(id string) []byte { return []byte(id + " revoked") }

// memberEntry changes whenever the device gains or loses a binding in the group.
func memberEntry(tx *bbolt.Tx, group string, device []byte) string {
	return string(tx.Bucket(memberBucket).Get(memberKey(group, device)))
}

// removeMember drops a binding from the indexes, leaving left in its place in
// the group unless that is nil.
func removeMember(tx *bbolt.Tx, id string, b *binding, left []byte) error {
	if err := tx.Bucket(deviceBucket).Delete(deviceEntry(b.DeviceKey, id)); err != nil {
		return err
	}
	members, key := tx.Bucket(memberBucket), memberKey(b.Group, b.DeviceKey)
	if entry := members.Get(key); string(entry) != id && !bytes.Equal(entry, tombstone(id)) {
		return nil // a newer binding for the same device owns the entry
	}
	if left != nil {
		return members.Put(key, left)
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

// deviceBindings counts a device's live bindings in every group. A corrupt one
// counts until it expires, but does not stop the device from enrolling again.
func deviceBindings(tx *bbolt.Tx, device []byte, now time.Time) int {
	count := 0
	cursor := tx.Bucket(deviceBucket).Cursor()
	for k, _ := cursor.Seek(device); bytes.HasPrefix(k, device); k, _ = cursor.Next() {
		b, err := getRecord[binding](tx, bindingBucket, k[len(device):])
		if err != nil || b.live(now) {
			count++
		}
	}
	return count
}

func liveEnrollment(tx *bbolt.Tx, key []byte, now time.Time) (*enrollment, error) {
	e, err := getRecord[enrollment](tx, enrollmentBucket, key)
	if err != nil || e == nil {
		return nil, err
	}
	if now.UnixMilli() >= e.ExpiresAtMS {
		// It expired since the sweep. Remove it here so the key can be reused.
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
		if err := addAttempts(tx, old.pool(), -1); err != nil {
			return err
		}
	}
	if changed == nil {
		return tx.Bucket(enrollmentBucket).Delete(key)
	}
	if err := tx.Bucket(expiryBucket).Put(expiryKey(changed.ExpiresAtMS, enrollmentKind, key), changed.pool()); err != nil {
		return err
	}
	if err := addAttempts(tx, changed.pool(), 1); err != nil {
		return err
	}
	return putRecord(tx, enrollmentBucket, key, changed)
}

var (
	unverifiedCount = []byte("unverified")
	verifiedCount   = []byte("verified")
)

func groupCount(group string) []byte { return []byte("verified\x00" + group) }

func attemptCount(tx *bbolt.Tx, key []byte) int {
	raw := tx.Bucket(countBucket).Get(key)
	if len(raw) != 8 {
		return 0
	}
	return int(binary.BigEndian.Uint64(raw))
}

// addAttempts changes a pool's count, and the verified total for a verified
// group's pool. An empty pool changes nothing.
func addAttempts(tx *bbolt.Tx, pool []byte, delta int) error {
	var keys [][]byte
	switch {
	case len(pool) == 0:
	case bytes.Equal(pool, unverifiedCount):
		keys = [][]byte{unverifiedCount}
	default:
		keys = [][]byte{verifiedCount, pool}
	}
	for _, key := range keys {
		count := attemptCount(tx, key) + delta
		if count <= 0 { // leave nothing behind for a finished group
			if err := tx.Bucket(countBucket).Delete(key); err != nil {
				return err
			}
			continue
		}
		if err := tx.Bucket(countBucket).Put(key, binary.BigEndian.AppendUint64(nil, uint64(count))); err != nil {
			return err
		}
	}
	return nil
}

func expiryKey(expiresAtMS int64, kind byte, key []byte) []byte {
	return append(append(binary.BigEndian.AppendUint64(nil, uint64(expiresAtMS)), kind), key...)
}

func memberKey(group string, deviceKey []byte) []byte {
	return append([]byte(group+"\x00"), deviceKey...)
}

func deviceEntry(deviceKey []byte, bindingID string) []byte {
	return append(bytes.Clone(deviceKey), bindingID...)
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
