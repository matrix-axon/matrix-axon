import CryptoKit
import Darwin
import Foundation
import ImageIO
import os

/// One lock guards the descriptor, manifests, quota reservations and ownership.
/// Provider and network operations run outside it. Every completion carries a
/// session generation and owner fence; a lease expiry never authorizes replay.
public final class ShareStore {
  private static let log = Logger(subsystem: "org.matrixaxon.axon", category: "incoming-share")
  public let root: URL
  private let now: () -> TimeInterval
  private let fm = FileManager.default

  public init(root: URL, now: @escaping () -> TimeInterval = { Date().timeIntervalSince1970 })
    throws
  {
    self.root = root
    self.now = now
    try fm.createDirectory(at: root, withIntermediateDirectories: true)
    guard (try root.resourceValues(forKeys: [.isSymbolicLinkKey])).isSymbolicLink != true else {
      throw ShareFailure.invalid
    }
    try protect(root)
  }

  public func coordinated<T>(_ action: () throws -> T) throws -> T {
    let descriptor = open(
      root.appendingPathComponent(".lock").path, O_CREAT | O_RDWR | O_NOFOLLOW | O_NONBLOCK, 0o600)
    guard descriptor >= 0 else { throw ShareFailure.unavailable }
    defer { close(descriptor) }
    var lockInfo = stat()
    guard fstat(descriptor, &lockInfo) == 0, (lockInfo.st_mode & S_IFMT) == S_IFREG else {
      throw ShareFailure.invalid
    }
    let deadline = Date().addingTimeInterval(3)
    while flock(descriptor, LOCK_EX | LOCK_NB) != 0 {
      guard errno == EWOULDBLOCK, Date() < deadline else { throw ShareFailure.busy }
      usleep(10_000)
    }
    defer { flock(descriptor, LOCK_UN) }
    return try action()
  }

  public func session() throws -> ShareSession? {
    try coordinated { try readSession() }
  }
  public func checkTransport() throws {
    try coordinated {
      guard let session = try readSession() else { throw ShareFailure.authentication }
      guard URL(string: session.server)?.scheme == "https" else { throw ShareFailure.httpsRequired }
    }
  }

  private struct RememberedDestination: Codable {
    var installation: String
    var generation: String
    var server: String
    var account: String
    var room: String?
  }
  private var destinationPath: URL { root.appendingPathComponent("last-destination.json") }

  /// Suggestions never authorize sending: restore only choices present in a
  /// fresh destination list, and never substitute a different account or room.
  public func suggestedDestination(_ manifest: ShareManifest, destinations: [ShareDestination])
    throws
    -> (account: String, room: String)
  {
    try coordinated {
      try validateSession(manifest)
      var account = manifest.accountId
      var room = manifest.roomId
      if account == nil, let session = try readSession(),
        let saved = try? decode(RememberedDestination.self, from: destinationPath),
        saved.installation == session.installation, saved.generation == session.generation,
        saved.server == session.server
      {
        account = saved.account
        room = saved.room
      }
      guard let account, destinations.contains(where: { $0.account_id == account }) else {
        return ("", "")
      }
      let selectedRoom = destinations.contains { $0.account_id == account && $0.room_id == room }
      return (account, selectedRoom ? room ?? "" : "")
    }
  }

  // Called under the same cross-process lock as the manifest update. This is
  // a convenience preference, so failure must not hide a committed revision.
  private func rememberDestination(_ manifest: ShareManifest) {
    do {
      guard let account = manifest.accountId, UUID(uuidString: account) != nil,
        (manifest.roomId?.utf8.count ?? 0) <= 4096,
        let session = try readSession()
      else { return }
      try write(
        RememberedDestination(
          installation: session.installation, generation: session.generation,
          server: session.server, account: account, room: manifest.roomId),
        to: destinationPath)
    } catch { Self.log.error("share_destination_preference_save_failed") }
  }

  private func forgetDestination(account: String? = nil) throws {
    guard fm.fileExists(atPath: destinationPath.path) else { return }
    if let account, let saved = try? decode(RememberedDestination.self, from: destinationPath),
      saved.account != account
    {
      return
    }
    try fm.removeItem(at: destinationPath)
  }

  /// The app alone calls this. Replacing identity invalidates content before
  /// publishing a descriptor for the replacement; refresh preserves generation.
  public func publish(_ session: ShareSession, credential: () throws -> Void) throws {
    _ = try publish(make: { _ in session }, credential: credential)
  }

  public func publish(
    make: (ShareSession?) throws -> ShareSession,
    credential: () throws -> Void
  ) throws -> ShareSession {
    try coordinated {
      let intent = root.appendingPathComponent("session.pending.json")
      let previous = try readStagingSession()
      let session = try make(previous)
      // Remove authority first. A killed Keychain writer leaves no readable
      // descriptor, never a new descriptor paired with an old credential.
      let descriptor = root.appendingPathComponent("session.json")
      try write(session, to: intent)
      if fm.fileExists(atPath: descriptor.path) { try fm.removeItem(at: descriptor) }
      let replaced =
        previous?.generation != session.generation || previous?.installation != session.installation
      if replaced || previous?.server != session.server { try forgetDestination() }
      for item in try directories() {
        let old = try? load(item.lastPathComponent)
        if replaced || (old != nil && old?.session != session.generation) {
          try fm.removeItem(at: item)
        }
      }
      try credential()
      try write(session, to: descriptor)
      try fm.removeItem(at: intent)
      return session
    }
  }

  // Only for operations already holding the store's lock.
  func sessionLocked() throws -> ShareSession? { try readSession() }

  public func create(text: String, importFailures: [String] = []) throws -> ShareManifest {
    try coordinated {
      guard let session = try readSession(),
        session.stagingAllowed ?? session.credentialAvailable
      else { throw ShareFailure.authentication }
      guard text.utf8.count <= ShareLimits.textBytes else { throw ShareFailure.quota }
      let records = try reconcileLocked()
      guard records.count < ShareLimits.pendingCount else {
        Self.log.info(
          "share_pending_limit count=\(records.count) limit=\(ShareLimits.pendingCount)")
        throw ShareFailure.pendingLimit
      }
      guard
        (try usedBytes(records)) + text.utf8.count + ShareLimits.metadataReservation
          <= ShareLimits.pendingBytes
      else { throw ShareFailure.quota }
      var manifest = ShareManifest(createdAt: now(), session: session.generation, text: text)
      manifest.importFailures = importFailures
      let directory = try directory(manifest.id)
      try fm.createDirectory(at: directory, withIntermediateDirectories: false)
      try protect(directory)
      try save(manifest)
      Self.log.info(
        "share_created share_id=\(manifest.id, privacy: .public) bytes=\(manifest.bytes)")
      return manifest
    }
  }

  public func list() throws -> [ShareManifest] { try coordinated { try reconcileLocked() } }

  private struct Cleanup: Codable {
    var reset = false
    var accounts: [String] = []
  }

  private func readCleanup(from path: URL) throws -> Cleanup {
    do {
      let state = try decode(Cleanup.self, from: path)
      guard state.accounts.count <= 128,
        state.accounts.allSatisfy({ UUID(uuidString: $0) != nil })
      else { throw ShareFailure.invalid }
      return state
    } catch {
      // Never infer an empty journal from lost cleanup intent. Persist the
      // conservative replacement before attempting any shared-container work.
      let reset = Cleanup(reset: true)
      try write(reset, to: path)
      Self.log.error("share_cleanup_journal_repaired_full_reset")
      return reset
    }
  }

  /// The app uses a separate private root for this bounded, credential-free
  /// journal. It remains writable when the shared container is unavailable.
  public func recordCleanup(account: String? = nil) throws {
    if let account, UUID(uuidString: account) == nil { throw ShareFailure.invalid }
    try coordinated {
      let path = root.appendingPathComponent("cleanup.json")
      var state =
        fm.fileExists(atPath: path.path) ? try readCleanup(from: path) : Cleanup()
      if let account {
        if !state.reset && !state.accounts.contains(account) { state.accounts.append(account) }
        if state.accounts.count > 128 {
          state.reset = true
          state.accounts = []
        }
      } else {
        state.reset = true
        state.accounts = []
      }
      try write(state, to: path)
    }
  }

  public func reconcileCleanup(into destination: ShareStore) throws {
    try coordinated {
      let path = root.appendingPathComponent("cleanup.json")
      guard fm.fileExists(atPath: path.path) else { return }
      var state = try readCleanup(from: path)
      if state.reset {
        try destination.invalidateSession()
        state.reset = false
        try write(state, to: path)
      }
      let deadline = Date().addingTimeInterval(3)
      while let account = state.accounts.first {
        guard Date() < deadline else { throw ShareFailure.busy }
        try destination.clearAccount(account)
        state.accounts.removeFirst()
        try write(state, to: path)
      }
      try fm.removeItem(at: path)
    }
  }

  public func invalidateSession() throws {
    try coordinated {
      // Commit the fence before attempting any fallible deletion. Keeping this
      // intent also blocks inherited credentials until the app next publishes.
      let tombstone = ShareSession(
        installation: UUID().uuidString,
        server: "https://unconfigured.invalid", credentialAvailable: false, expiresAt: nil)
      try write(tombstone, to: root.appendingPathComponent("session.pending.json"))
      do { try forgetDestination() } catch { Self.log.error("share_destination_cleanup_deferred") }
      for directory in (try? directories()) ?? [] {
        do { try fm.removeItem(at: directory) } catch { Self.log.error("share_cleanup_deferred") }
      }
    }
  }

  public func owned(_ id: String, owner: String, account: String?) throws -> ShareManifest {
    try coordinated {
      let manifest = try ownedLocked(id, owner: owner)
      guard manifest.accountId == account else { throw ShareFailure.stale }
      return manifest
    }
  }

  /// Refresh a local revision without adopting another consumer's ownership.
  public func refreshOwned(_ id: String, owner: String) throws -> ShareManifest {
    try coordinated { try ownedLocked(id, owner: owner) }
  }
  private func ownedLocked(_ id: String, owner: String) throws -> ShareManifest {
    let manifest = try load(id)
    try validateOwner(manifest, owner)
    return manifest
  }

  public func clearAccount(_ account: String) throws {
    guard UUID(uuidString: account) != nil else { throw ShareFailure.invalid }
    try coordinated {
      try forgetDestination(account: account)
      for manifest in try readAll() where manifest.accountId == account {
        try fm.removeItem(at: directory(manifest.id))
      }
    }
  }

  public func claim(_ id: String) throws -> ShareManifest {
    try coordinated {
      _ = try reconcileLocked()
      var manifest = try load(id)
      try validateSession(manifest)
      guard manifest.owner == nil else {
        Self.log.info("share_claim_busy share_id=\(id, privacy: .public)")
        throw ShareFailure.busy
      }
      manifest.owner = UUID().uuidString
      manifest.leaseUntil = min(
        now() + ShareLimits.lease, manifest.createdAt + ShareLimits.retention)
      manifest.revision += 1
      try save(manifest)
      Self.log.info("share_claimed share_id=\(id, privacy: .public) revision=\(manifest.revision)")
      return manifest
    }
  }

  public func update(_ proposed: ShareManifest, release: Bool = false) throws -> ShareManifest {
    try coordinated {
      let current = try load(proposed.id)
      try validateSession(current)
      guard proposed.session == current.session, proposed.owner != nil,
        proposed.owner == current.owner, proposed.revision == current.revision,
        (current.leaseUntil ?? 0) > now(), proposed.files.count == current.files.count,
        proposed.createdAt == current.createdAt,
        proposed.version == current.version
      else { throw ShareFailure.stale }
      for (before, after) in zip(current.files, proposed.files) {
        var descriptor = after
        descriptor.operation = before.operation
        descriptor.caption = before.caption
        guard before == descriptor else { throw ShareFailure.invalid }
        if let from = before.operation, let to = after.operation {
          try validateTransition(from: from, to: to)
        } else if before.operation != after.operation {
          throw ShareFailure.invalid
        }
      }
      guard proposed.uploadBytes <= ShareLimits.batchBytes,
        proposed.captionBytes <= ShareLimits.textBytes,
        proposed.files.allSatisfy({
          $0.thumbnail ? $0.caption == nil : $0.caption != nil
        }),
        (proposed.previews?.count ?? 0) <= 8
      else { throw ShareFailure.quota }
      guard
        proposed.previews?.allSatisfy({ ["source", "generated"].contains($0.provenance) }) ?? true
      else { throw ShareFailure.invalid }
      // Fixed metadata reservations already cover heartbeat/outcome updates.
      // Only content growth needs a cross-record quota scan; never cache a
      // process-local total that another App Group consumer could invalidate.
      if proposed.bytes > current.bytes {
        guard
          proposed.bytes + (try reservations(in: directory(proposed.id))) <= ShareLimits.batchBytes,
          (try usedBytes(readAll())) - current.bytes + proposed.bytes <= ShareLimits.pendingBytes
        else { throw ShareFailure.quota }
      }
      // Confirmed results are immutable, including their destination/caption.
      try validateContentChange(from: current, to: proposed)
      try validateTransition(from: current.operation, to: proposed.operation)
      var next = proposed
      let removed = removeUnusedThumbnails(from: current, next: &next)
      next.revision += 1
      next.leaseUntil =
        release ? nil : min(now() + ShareLimits.lease, next.createdAt + ShareLimits.retention)
      if release { next.owner = nil }
      try save(next)
      if release { Self.log.info("share_released share_id=\(next.id, privacy: .public)") }
      if next.accountId != current.accountId || next.roomId != current.roomId {
        rememberDestination(next)
      }
      Self.log.info(
        "share_updated share_id=\(next.id, privacy: .public) state=\(next.operation.state.rawValue, privacy: .public) revision=\(next.revision)"
      )
      for file in next.files {
        if let operation = file.operation,
          current.files.first(where: { $0.id == file.id })?.operation != operation
        {
          Self.log.info(
            "share_item_updated share_id=\(next.id, privacy: .public) item_id=\(file.id, privacy: .public) state=\(operation.state.rawValue, privacy: .public)"
          )
        }
      }
      deleteFiles(removed, share: next.id)
      return next
    }
  }

  private func validateContentChange(from current: ShareManifest, to proposed: ShareManifest) throws
  {
    let fixedDestination = current.files.contains { file in
      guard let state = file.operation?.state else { return false }
      return state == .sent || state == .dispatching || state == .unknown
    }
    if current.operation.state == .sent || current.operation.state == .dispatching
      || current.operation.state == .unknown || fixedDestination
    {
      guard current.operation.state != .sent || proposed.operation == current.operation,
        proposed.text == current.text,
        proposed.accountId == current.accountId, proposed.roomId == current.roomId,
        proposed.previews == current.previews,
        proposed.files.map(\.caption) == current.files.map(\.caption)
      else { throw ShareFailure.invalid }
    }
  }

  private func removeUnusedThumbnails(from current: ShareManifest, next: inout ShareManifest)
    -> [ShareFile]
  {
    let retainedThumbnails = Set(next.previews?.compactMap(\.thumbnail) ?? [])
    let removed = current.files.filter { file in
      file.thumbnail && current.previews?.contains(where: { $0.thumbnail == file.id }) == true
        && !retainedThumbnails.contains(file.id)
    }
    next.files.removeAll { file in removed.contains(where: { $0.id == file.id }) }
    return removed
  }

  private func deleteFiles(_ files: [ShareFile], share: String) {
    for file in files { try? fm.removeItem(at: directory(share).appendingPathComponent(file.id)) }
  }

  public func discard(_ id: String, owner: String? = nil, completed: Bool = false) throws {
    try coordinated {
      let current: ShareManifest
      do { current = try load(id) } catch {
        // Unreadable records have no trusted ownership or delivery metadata.
        // The UI requires explicit discard; acknowledgment must still fail.
        guard !completed else { throw ShareFailure.invalid }
        try fm.removeItem(at: directory(id))
        return
      }
      // Explicit local deletion also recovers orphaned drafts after a lost
      // session descriptor. Acknowledgment still requires the original session.
      let active = current.owner != nil && (current.leaseUntil ?? 0) > now()
      if completed {
        try validateSession(current)
        guard !active || current.owner == owner else { throw ShareFailure.busy }
        guard current.completed else { throw ShareFailure.invalid }
      } else {
        // An obsolete composer must never delete a newly claimed draft.
        if let owner, current.owner != owner { throw ShareFailure.stale }
        // This lock also guards the durable dispatch transition. Removing an
        // idle draft fences all old writers before any subsequent send; once
        // dispatch intent exists, keep its outcome until the request settles.
        if active && Self.operations(current).contains(where: { $0.state == .dispatching }) {
          Self.log.info("share_discard_sending share_id=\(id, privacy: .public)")
          throw ShareFailure.sending
        }
      }
      try fm.removeItem(at: directory(id))
      Self.log.info("share_discarded share_id=\(id, privacy: .public)")
    }
  }

  /// Closing a completed composer acknowledges its result. Uncertain sends
  /// keep their delivery record; neither path authorizes replay.
  public func cancelComposer(_ manifest: ShareManifest) throws {
    try coordinated {
      var current: ShareManifest
      do { current = try load(manifest.id) } catch ShareFailure.missingFile { return }
      guard let owner = manifest.owner, current.owner == owner,
        current.session == manifest.session
      else { throw ShareFailure.stale }
      if current.completed {
        try validateSession(current)
      } else if Self.operations(current).contains(where: {
        [.dispatching, .unknown, .sent].contains($0.state)
      }) {
        Self.releaseForRecovery(&current)
        current.revision += 1
        try save(current)
        Self.log.info("share_cancel_retained share_id=\(current.id, privacy: .public)")
        return
      }
      try fm.removeItem(at: directory(current.id))
      Self.log.info("share_cancel_discarded share_id=\(current.id, privacy: .public)")
    }
  }

  private static func operations(_ manifest: ShareManifest) -> [ShareOperation] {
    manifest.deliveryOperations
  }

  private static func releaseForRecovery(_ manifest: inout ShareManifest) {
    manifest.owner = nil
    manifest.leaseUntil = nil
    if manifest.operation.state == .dispatching { manifest.operation.state = .unknown }
    if manifest.operation.state == .uploading { manifest.operation.state = .ready }
    for index in manifest.files.indices {
      if manifest.files[index].operation?.state == .dispatching {
        manifest.files[index].operation?.state = .unknown
      }
      if manifest.files[index].operation?.state == .uploading {
        manifest.files[index].operation?.state = .ready
      }
    }
  }

  /// A private file, inside the owned share's protected directory, for bytes
  /// that intake derives itself rather than receives from a provider (an
  /// in-memory image encoded as PNG). The file is created and protected before
  /// `body` writes it, and removed afterwards. If the extension dies first,
  /// the file is not in the manifest, so reconciliation removes it once the
  /// lease lapses, like any other unreferenced staged file; until then it is
  /// charged to the pending budget.
  public func withScratchFile<T>(
    _ id: String, owner: String, pathExtension: String, _ body: (URL) throws -> T
  ) throws -> T {
    guard pathExtension.range(of: "^[a-z0-9]{1,8}$", options: .regularExpression) != nil else {
      throw ShareFailure.invalid
    }
    let scratch = try coordinated { () throws -> URL in
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      let url = try directory(id).appendingPathComponent("scratch-" + UUID().uuidString)
        .appendingPathExtension(pathExtension)
      let descriptor = open(url.path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW, 0o600)
      guard descriptor >= 0 else { throw ShareFailure.unavailable }
      close(descriptor)
      do { try protect(url) } catch {
        try? fm.removeItem(at: url)
        throw error
      }
      return url
    }
    defer { try? fm.removeItem(at: scratch) }
    return try body(scratch)
  }

  /// Copies temporary provider files while their access grant is still valid.
  /// Reserve the maximum accepted size first; a killed writer's reservation is
  /// kept until its fenced lease expires. No full-file allocation is needed.
  public func importFile(
    _ id: String, owner: String, source: URL, name: String,
    mime: String, thumbnail: Bool = false, photo: Bool = false,
    check: () throws -> Void = {}
  ) throws -> ShareManifest {
    try check()
    guard source.isFileURL, !photo || !thumbnail else { throw ShareFailure.invalid }
    guard mime.utf8.count <= 128, mime.rangeOfCharacter(from: .controlCharacters) == nil else {
      throw ShareFailure.invalid
    }
    let scoped = source.startAccessingSecurityScopedResource()
    defer { if scoped { source.stopAccessingSecurityScopedResource() } }
    let fileId = UUID().uuidString
    var cap = thumbnail ? ShareLimits.thumbnailBytes : ShareLimits.batchBytes
    let reservation = try coordinated { () throws -> URL in
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard thumbnail || manifest.files.filter({ !$0.thumbnail }).count < ShareLimits.files
      else { throw ShareFailure.quota }
      guard !thumbnail || manifest.files.filter(\.thumbnail).count < 16 else {
        throw ShareFailure.quota
      }
      let records = try readAll()
      let pending = try usedBytes(records)
      let local = try reservations(in: directory(id))
      cap = min(
        cap, ShareLimits.batchBytes - manifest.bytes - local,
        ShareLimits.pendingBytes - pending)
      guard cap > 0 else { throw ShareFailure.quota }
      let target = try directory(id).appendingPathComponent(fileId + ".part")
      try write(cap, to: target.appendingPathExtension("reservation"))
      return target
    }
    defer {
      try? coordinated {
        try? fm.removeItem(at: reservation)
        try? fm.removeItem(at: reservation.appendingPathExtension("reservation"))
      }
    }
    let input = open(source.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
    guard input >= 0 else { throw ShareFailure.missingFile }
    defer { close(input) }
    var info = stat()
    guard fstat(input, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG else {
      throw ShareFailure.invalid
    }
    guard info.st_size <= cap else { throw ShareFailure.quota }
    let output = open(reservation.path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW, 0o600)
    guard output >= 0 else { throw ShareFailure.unavailable }
    defer { close(output) }
    try protect(reservation)
    var buffer = [UInt8](repeating: 0, count: 64 * 1024)
    var bytes = 0
    var hash = SHA256()
    let deadline = Date().addingTimeInterval(60)
    while true {
      try check()
      guard Date() < deadline else { throw ShareFailure.expired }
      let count = Darwin.read(input, &buffer, buffer.count)
      guard count >= 0 else { throw ShareFailure.unavailable }
      if count == 0 { break }
      bytes += count
      guard bytes <= cap else { throw ShareFailure.quota }
      hash.update(data: Data(buffer.prefix(count)))
      try buffer.withUnsafeBytes { raw in
        var offset = 0
        while offset < count {
          let written = Darwin.write(output, raw.baseAddress!.advanced(by: offset), count - offset)
          guard written > 0 else { throw ShareFailure.unavailable }
          offset += written
        }
      }
    }
    guard fsync(output) == 0 else { throw ShareFailure.unavailable }
    if thumbnail { try Self.validateThumbnail(Data(contentsOf: reservation), mime: mime) }
    let inspected = try photo ? PhotoShare.inspect(reservation) : nil
    let actualMime = inspected?.mime ?? mime
    let digest = hash.finalize().map { String(format: "%02x", $0) }.joined()
    try check()
    let imported = try coordinated {
      try check()
      var manifest = try load(id)
      try validateOwner(manifest, owner)
      guard thumbnail || manifest.files.filter({ !$0.thumbnail }).count < ShareLimits.files else {
        throw ShareFailure.quota
      }
      guard manifest.bytes + bytes <= ShareLimits.batchBytes else { throw ShareFailure.quota }
      let destination = try directory(id).appendingPathComponent(fileId)
      try fm.moveItem(at: reservation, to: destination)
      var committed = false
      defer { if !committed { try? fm.removeItem(at: destination) } }
      manifest.files.append(
        ShareFile(
          id: fileId, name: photo ? PhotoShare.originalFilename(Self.displayName(name), mime: actualMime) : Self.displayName(name), mime: actualMime,
          bytes: bytes, digest: digest,
          thumbnail: thumbnail, operation: thumbnail ? nil : ShareOperation(), caption: thumbnail ? nil : ""))
      manifest.revision += 1
      try save(manifest, didPublish: { committed = true })
      try? fm.removeItem(at: reservation.appendingPathExtension("reservation"))
      return manifest
    }
    if let inspected {
      do { try cachePhotoThumbnail(id, file: fileId, owner: owner, digest: digest, data: inspected.thumbnail) }
      catch { Self.log.error("share_photo_preview_cache_failed share_id=\(id, privacy: .public) item_id=\(fileId, privacy: .public) category=\((error as? ShareFailure)?.rawValue ?? "storage", privacy: .public)") }
    }
    return imported
  }

  /// Removal leaves the source message and other photo captions intact; delivered batches are fixed.
  public func removeFile(_ input: ShareManifest, file: String) throws -> ShareManifest {
    try coordinated {
      var current = try load(input.id)
      try validateOwner(current, input.owner ?? "")
      guard current.revision == input.revision else { throw ShareFailure.stale }
      guard
        Self.operations(current).allSatisfy({ [.ready, .failed, .uploaded].contains($0.state) }),
        let item = current.files.first(where: { $0.id == file && !$0.thumbnail })
      else { throw ShareFailure.invalid }
      current.files.removeAll { $0.id == file }
      let removed = [item]
      current.revision += 1
      try save(current)
      deleteFiles(removed, share: current.id)
      for item in removed { try? fm.removeItem(at: photoCacheURL(current.id, file: item.id)) }
      Self.log.info(
        "share_photo_removed share_id=\(current.id, privacy: .public) item_id=\(item.id, privacy: .public)"
      )
      return current
    }
  }

  public static func validPhotoName(_ name: String) -> Bool {
    let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
    return !trimmed.isEmpty && trimmed.utf8.count <= 255 && displayName(trimmed) == trimmed
  }

  /// Only the display name changes; retained paths, captions and upload identities stay fixed.
  public func renameFile(_ input: ShareManifest, file: String, name: String) throws -> ShareManifest {
    try coordinated {
      var current = try load(input.id)
      try validateOwner(current, input.owner ?? "")
      guard current.revision == input.revision else { throw ShareFailure.stale }
      guard Self.validPhotoName(name),
        Self.operations(current).allSatisfy({ [.ready, .failed, .uploaded].contains($0.state) }),
        let index = current.files.firstIndex(where: { $0.id == file && !$0.thumbnail && $0.mime.hasPrefix("image/") })
      else { throw ShareFailure.invalid }
      current.files[index].name = name.trimmingCharacters(in: .whitespacesAndNewlines)
      current.revision += 1
      try save(current)
      Self.log.info("share_photo_renamed share_id=\(current.id, privacy: .public) item_id=\(file, privacy: .public)")
      return current
    }
  }

  /// Reorder descriptors atomically; captions and retained bytes stay with their IDs.
  public func reorderFiles(_ input: ShareManifest, order: [String]) throws -> ShareManifest {
    try coordinated {
      var current = try load(input.id)
      try validateOwner(current, input.owner ?? "")
      guard current.revision == input.revision else { throw ShareFailure.stale }
      guard Self.operations(current).allSatisfy({ [.ready, .failed, .uploaded].contains($0.state) })
      else { throw ShareFailure.invalid }
      let photos = current.files.filter { !$0.thumbnail }
      guard order.count == photos.count, Set(order).count == order.count,
        Set(order) == Set(photos.map(\.id)) else { throw ShareFailure.invalid }
      let indexed = Dictionary(uniqueKeysWithValues: photos.map { ($0.id, $0) })
      current.files = order.map { indexed[$0]! } + current.files.filter { $0.thumbnail }
      current.revision += 1
      try save(current)
      Self.log.info("share_photos_reordered share_id=\(current.id, privacy: .public) count=\(photos.count)")
      return current
    }
  }

  private static func displayName(_ input: String) -> String {
    var bounded = ""
    var bytes = 0
    for scalar in input.unicodeScalars {
      let count = scalar.utf8.count
      if bytes + count > 255 { break }
      bytes += count
      if !CharacterSet.controlCharacters.contains(scalar)
        && scalar.properties.generalCategory != .format
      {
        bounded.unicodeScalars.append(scalar)
      }
    }
    let leaf =
      bounded.replacingOccurrences(of: "\\", with: "/").split(separator: "/").last.map(String.init)
      ?? ""
    let name = leaf.trimmingCharacters(in: .whitespacesAndNewlines)
    return name.isEmpty || name == "." || name == ".." ? "attachment" : name
  }

  /// One manifest rename commits an entire batch choice; originals never change.
  public func setPhotoSize(
    _ input: ShareManifest, size: SharePhotoSize, file: String? = nil,
    cancellation: ShareCancellation = ShareCancellation()
  ) throws -> ShareManifest {
    let snapshot = try coordinated { () throws -> ShareManifest in
      let current = try load(input.id)
      try validateOwner(current, input.owner ?? "")
      guard current.revision == input.revision else { throw ShareFailure.stale }
      guard
        Self.operations(current).allSatisfy({ [.ready, .failed, .uploaded].contains($0.state) })
      else { throw ShareFailure.invalid }
      return current
    }
    let targets = snapshot.files.filter { !$0.thumbnail && (file == nil || $0.id == file) }
    guard !targets.isEmpty, targets.allSatisfy({ $0.mime.hasPrefix("image/") }) else {
      throw ShareFailure.invalid
    }
    var next = snapshot
    // Older readers must refuse a choice they would otherwise silently ignore.
    next.version = max(next.version, 2)
    let deadline = Date().addingTimeInterval(60)
    let targetIDs = Set(targets.map(\.id))
    var uploadBytes = snapshot.captionBytes + snapshot.files.filter { !targetIDs.contains($0.id) }
      .reduce(0) { $0 + $1.uploadBytes }
    // Unchanged representations are already known. Every target needs at
    // least one byte; reject an impossible budget before opening originals.
    guard uploadBytes <= ShareLimits.batchBytes,
      targets.count <= ShareLimits.batchBytes - uploadBytes
    else { throw ShareFailure.quota }
    if size == .original {
      guard targets.reduce(uploadBytes, { $0 + $1.bytes }) <= ShareLimits.batchBytes
      else { throw ShareFailure.quota }
    }
    for target in targets {
      try cancellation.check()
      guard Date() < deadline else { throw ShareFailure.expired }
      let bytes: Int
      var chosen = size
      if size == .original {
        bytes = target.bytes
      } else {
        bytes = try withVerifiedFile(snapshot.id, file: target.id, owner: snapshot.owner!) {
          url, original in
          try autoreleasepool {
            do {
              return try PhotoShare.resized(url, size: size, cancellation: cancellation)?.data.count
                ?? original.bytes
            } catch ShareFailure.photoResizeUnsupported where file == nil {
              chosen = .original
              return original.bytes
            }
          }
        }
      }
      // Compressed output sizes are only known after encoding. Fail as soon
      // as the running total exceeds the cap instead of resizing later items.
      guard bytes <= ShareLimits.batchBytes - uploadBytes else { throw ShareFailure.quota }
      uploadBytes += bytes
      guard let index = next.files.firstIndex(where: { $0.id == target.id }) else {
        throw ShareFailure.stale
      }
      next.files[index].photoSize = chosen
      next.files[index].photoBytes = bytes
      // A previous upload handle describes the previous representation.
      next.files[index].operation?.state = .ready
      next.files[index].operation?.uploadId = nil
      next.files[index].operation?.failure = nil
    }
    return try coordinated {
      try cancellation.check()
      guard Date() < deadline else { throw ShareFailure.expired }
      let current = try load(snapshot.id)
      try validateOwner(current, snapshot.owner!)
      guard current.revision == snapshot.revision else { throw ShareFailure.stale }
      guard
        next.uploadBytes <= ShareLimits.batchBytes
      else { throw ShareFailure.quota }
      next.revision += 1
      next.leaseUntil = min(now() + ShareLimits.lease, next.createdAt + ShareLimits.retention)
      try save(next)
      Self.log.info(
        "share_photo_size_updated share_id=\(next.id, privacy: .public) count=\(targets.count) size=\(size.rawValue, privacy: .public)"
      )
      return next
    }
  }

  /// Both extension and app recovery regenerate the saved representation here.
  /// Temporary encoded bytes reserve pending quota and disappear after upload.
  public func withUploadFile<T>(
    _ id: String, file: String, owner: String,
    cancellation: ShareCancellation = ShareCancellation(),
    use: (URL, ShareFile) throws -> T
  ) throws -> T {
    try withVerifiedFile(id, file: file, owner: owner) { url, original in
      try cancellation.check()
      let output = try autoreleasepool {
        try PhotoShare.resized(
          url, size: original.photoSize ?? .original, cancellation: cancellation)
      }
      guard let output else {
        var uploaded = original
        uploaded.name = PhotoShare.originalFilename(original.name, mime: original.mime)
        return try use(url, uploaded)
      }
      let temporary = try coordinated { () throws -> URL in
        let current = try load(id)
        try validateOwner(current, owner)
        guard current.files.first(where: { $0.id == file }) == original else {
          throw ShareFailure.stale
        }
        guard try usedBytes(readAll()) + output.data.count <= ShareLimits.pendingBytes,
          current.uploadBytes - original.uploadBytes + output.data.count <= ShareLimits.batchBytes
        else { throw ShareFailure.quota }
        let temporary = try directory(id).appendingPathComponent(
          "photo-upload-" + UUID().uuidString + ".part")
        try write(output.data.count, to: temporary.appendingPathExtension("reservation"))
        return temporary
      }
      defer {
        try? coordinated {
          try? fm.removeItem(at: temporary)
          try? fm.removeItem(at: temporary.appendingPathExtension("reservation"))
        }
      }
      try writeBytes(output.data, to: temporary)
      try cancellation.check()
      try coordinated { try validateOwner(load(id), owner) }
      var uploaded = original
      uploaded.name = output.filename(original.name)
      uploaded.mime = output.mime
      uploaded.bytes = output.data.count
      uploaded.digest = SHA256.hash(data: output.data).map { String(format: "%02x", $0) }.joined()
      return try use(temporary, uploaded)
    }
  }

  private struct PhotoCache: Codable {
    var originalDigest: String
    var data: Data
    var digest: String
  }
  private static let photoCacheBytes = 3 * 1024 * 1024
  private func photoCacheURL(_ id: String, file: String) throws -> URL {
    guard UUID(uuidString: file) != nil else { throw ShareFailure.invalid }
    return try directory(id).appendingPathComponent(file + ".preview")
  }
  private func cachePhotoThumbnail(_ id: String, file: String, owner: String, digest: String, data: Data) throws {
    guard data.count <= ShareLimits.thumbnailBytes else { throw ShareFailure.quota }
    let cache = PhotoCache(originalDigest: digest, data: data,
      digest: SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined())
    let encoded = try JSONEncoder().encode(cache)
    guard encoded.count <= Self.photoCacheBytes else { throw ShareFailure.quota }
    let target = try coordinated { () throws -> URL in
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard manifest.files.contains(where: { $0.id == file && $0.digest == digest && !$0.thumbnail }) else { throw ShareFailure.stale }
      let target = try photoCacheURL(id, file: file)
      try? fm.removeItem(at: target)
      guard try usedBytes(readAll()) + encoded.count <= ShareLimits.pendingBytes else { throw ShareFailure.quota }
      let temporary = try directory(id).appendingPathComponent("photo-preview-" + UUID().uuidString + ".part")
      try write(encoded.count, to: temporary.appendingPathExtension("reservation"))
      return temporary
    }
    defer { try? coordinated {
      try? fm.removeItem(at: target)
      try? fm.removeItem(at: target.appendingPathExtension("reservation"))
    } }
    try writeBytes(encoded, to: target)
    try coordinated {
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard manifest.files.contains(where: { $0.id == file && $0.digest == digest && !$0.thumbnail }) else { throw ShareFailure.stale }
      let final = try photoCacheURL(id, file: file)
      guard rename(target.path, final.path) == 0 else { throw ShareFailure.unavailable }
    }
  }
  /// Display derivatives are bounded and tied to the immutable source digest.
  /// Legacy drafts generate one cache; repeated presentation never hashes originals.
  public func photoThumbnail(_ id: String, file: String, owner: String) throws -> Data {
    let cached = try coordinated { () throws -> Data? in
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard let original = manifest.files.first(where: { $0.id == file && !$0.thumbnail }), original.mime.hasPrefix("image/") else { throw ShareFailure.invalid }
      let path = try photoCacheURL(id, file: file)
      let fd = open(path.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
      guard fd >= 0 else { return nil }
      let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
      defer { try? handle.close() }
      var info = stat()
      guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG,
        info.st_size >= 0, info.st_size <= Self.photoCacheBytes,
        let bytes = try? handle.read(upToCount: Self.photoCacheBytes + 1),
        let cache = try? JSONDecoder().decode(PhotoCache.self, from: bytes),
        cache.originalDigest == original.digest, cache.data.count <= ShareLimits.thumbnailBytes,
        SHA256.hash(data: cache.data).map({ String(format: "%02x", $0) }).joined() == cache.digest
      else { return nil }
      return cache.data
    }
    if let cached { return cached }
    let (data, digest) = try withVerifiedFile(id, file: file, owner: owner) { url, original in
      (try PhotoShare.thumbnail(url), original.digest)
    }
    try cachePhotoThumbnail(id, file: file, owner: owner, digest: digest, data: data)
    return data
  }

  public func readFile(_ id: String, file: String, owner: String, offset: Int, count: Int) throws
    -> Data
  {
    try coordinated {
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard let item = manifest.files.first(where: { $0.id == file }), offset >= 0,
        count > 0, count <= 64 * 1024, offset <= item.bytes
      else { throw ShareFailure.invalid }
      let url = try directory(id).appendingPathComponent(item.id)
      let descriptor = open(url.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
      guard descriptor >= 0 else { throw ShareFailure.missingFile }
      defer { close(descriptor) }
      var data = Data(count: min(count, item.bytes - offset))
      let expected = data.count
      let actual = data.withUnsafeMutableBytes {
        pread(descriptor, $0.baseAddress, expected, off_t(offset))
      }
      guard actual == expected else { throw ShareFailure.missingFile }
      return data
    }
  }

  public func importThumbnail(
    _ id: String, owner: String, data: Data, mime: String, preview: SharePreview? = nil
  ) throws
    -> ShareManifest
  {
    guard data.count <= ShareLimits.thumbnailBytes else { throw ShareFailure.quota }
    try Self.validateThumbnail(data, mime: mime)
    return try coordinated {
      var manifest = try load(id)
      try validateOwner(manifest, owner)
      let original = manifest
      let fileId = UUID().uuidString
      if var preview {
        guard ["source", "generated"].contains(preview.provenance) else {
          throw ShareFailure.invalid
        }
        preview.thumbnail = fileId
        manifest.previews =
          (manifest.previews ?? []).filter { $0.matched_url != preview.matched_url } + [preview]
        guard manifest.previews!.count <= 8 else { throw ShareFailure.quota }
        try validateContentChange(from: original, to: manifest)
      }
      guard manifest.files.filter(\.thumbnail).count < 16 else { throw ShareFailure.quota }
      guard
        manifest.bytes + data.count + (try reservations(in: directory(id)))
          <= ShareLimits.batchBytes,
        manifest.uploadBytes + data.count <= ShareLimits.batchBytes,
        (try usedBytes(readAll())) + data.count <= ShareLimits.pendingBytes
      else { throw ShareFailure.quota }
      let destination = try directory(id).appendingPathComponent(fileId)
      var committed = false
      defer { if !committed { try? fm.removeItem(at: destination) } }
      try writeBytes(data, to: destination)
      manifest.files.append(
        ShareFile(
          id: fileId, name: "preview", mime: mime, bytes: data.count,
          digest: SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined(),
          thumbnail: true))
      manifest.revision += 1
      let removed = removeUnusedThumbnails(from: original, next: &manifest)
      try save(manifest, didPublish: { committed = true })
      deleteFiles(removed, share: id)
      return manifest
    }
  }

  private static func validateThumbnail(_ data: Data, mime: String) throws {
    let detected: String?
    if data.starts(with: [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
      detected = "image/png"
    } else if data.starts(with: [0xff, 0xd8, 0xff]) {
      detected = "image/jpeg"
    } else if data.count >= 12 && data.prefix(4) == Data("RIFF".utf8)
      && data[8..<12] == Data("WEBP".utf8)
    {
      detected = "image/webp"
    } else {
      detected = nil
    }
    guard detected == mime else { throw ShareFailure.invalid }
    _ = try checkedImageSource(data)
  }

  /// Inspect encoded bytes and dimensions before any pixel allocation.
  static func checkedImageSource(_ data: Data) throws -> CGImageSource {
    guard data.count <= ShareLimits.thumbnailBytes else { throw ShareFailure.quota }
    guard
      let source = CGImageSourceCreateWithData(
        data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary),
      let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
      let width = properties[kCGImagePropertyPixelWidth] as? Int,
      let height = properties[kCGImagePropertyPixelHeight] as? Int,
      width > 0, height > 0, width <= 4_000_000, height <= 4_000_000,
      width <= 4_000_000 / height
    else { throw ShareFailure.invalid }
    return source
  }

  /// Hash an APFS copy-on-write snapshot outside the shared lock, then use
  /// that exact snapshot for upload. Later edits/replacement of the retained
  /// path cannot change the verified bytes. A killed transfer's .part is
  /// reclaimed by normal expired-owner reconciliation.
  public func withVerifiedFile<T>(
    _ id: String, file: String, owner: String, use: (URL, ShareFile) throws -> T
  ) throws -> T {
    let (snapshot, item): (URL, ShareFile) = try coordinated {
      let manifest = try load(id)
      try validateOwner(manifest, owner)
      guard let item = manifest.files.first(where: { $0.id == file }) else {
        throw ShareFailure.missingFile
      }
      let directory = try directory(id)
      let descriptor = open(
        directory.appendingPathComponent(item.id).path,
        O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
      guard descriptor >= 0 else { throw ShareFailure.missingFile }
      defer { close(descriptor) }
      var info = stat()
      guard fstat(descriptor, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG,
        info.st_size == item.bytes
      else { throw ShareFailure.missingFile }
      let snapshot = directory.appendingPathComponent(UUID().uuidString + ".part")
      // Cloning shares immutable data extents; it does not copy/hash 100 MiB
      // under the lock or reserve a second full upload buffer on disk.
      guard fclonefileat(descriptor, AT_FDCWD, snapshot.path, 0) == 0 else {
        Self.log.error("share_snapshot_failed share_id=\(id, privacy: .public) errno=\(errno)")
        throw ShareFailure.unavailable
      }
      do { try protect(snapshot) } catch {
        try? fm.removeItem(at: snapshot)
        throw error
      }
      return (snapshot, item)
    }
    defer { try? fm.removeItem(at: snapshot) }
    let descriptor = open(snapshot.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
    guard descriptor >= 0 else { throw ShareFailure.missingFile }
    defer { close(descriptor) }
    let deadline = Date().addingTimeInterval(30)
    var hash = SHA256()
    var bytes = 0
    var buffer = [UInt8](repeating: 0, count: 64 * 1024)
    while true {
      guard Date() < deadline else { throw ShareFailure.expired }
      let count = Darwin.read(descriptor, &buffer, buffer.count)
      guard count >= 0 else { throw ShareFailure.missingFile }
      if count == 0 { break }
      bytes += count
      guard bytes <= item.bytes else { throw ShareFailure.missingFile }
      hash.update(data: Data(buffer.prefix(count)))
    }
    guard bytes == item.bytes,
      hash.finalize().map({ String(format: "%02x", $0) }).joined() == item.digest
    else { throw ShareFailure.missingFile }
    // Sign-out, discard and lease loss during hashing must fence dispatch.
    try coordinated { try validateOwner(load(id), owner) }
    return try use(snapshot, item)
  }

  public func validateSession(_ manifest: ShareManifest) throws {
    guard let session = try readStagingSession(), session.generation == manifest.session else {
      throw ShareFailure.stale
    }
  }

  private func validateOwner(_ manifest: ShareManifest, _ owner: String) throws {
    try validateSession(manifest)
    guard manifest.owner == owner, (manifest.leaseUntil ?? 0) > now() else {
      throw ShareFailure.stale
    }
  }

  private func validateTransition(from: ShareOperation, to: ShareOperation) throws {
    guard from.id == to.id else { throw ShareFailure.invalid }
    if from == to { return }
    let allowed: [DeliveryState: Set<DeliveryState>] = [
      .ready: [.uploading, .dispatching, .failed], .uploading: [.uploaded, .failed],
      .uploaded: [.uploading, .dispatching, .failed], .dispatching: [.sent, .failed, .unknown],
      .failed: [.ready], .unknown: [.ready], .sent: [],
    ]
    guard allowed[from.state]?.contains(to.state) == true,
      to.state != .sent || !(to.eventId ?? "").isEmpty
    else { throw ShareFailure.invalid }
  }

  private func reconcileLocked() throws -> [ShareManifest] {
    var result: [ShareManifest] = []
    let session = try readStagingSession()
    for file in try fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
    where file.pathExtension == "part" {
      try fm.removeItem(at: file)
    }
    for directory in try directories() {
      var manifest: ShareManifest
      do { manifest = try load(directory.lastPathComponent) } catch ShareFailure.missingFile {
        // A killed create may leave a directory without a published manifest.
        try fm.removeItem(at: directory)
        continue
      } catch {
        Self.log.error(
          "share_metadata_unavailable share_id=\(directory.lastPathComponent, privacy: .public)")
        result.append(unavailable(directory.lastPathComponent))
        continue
      }
      let active = manifest.owner != nil && (manifest.leaseUntil ?? 0) > now()
      if (session != nil && manifest.session != session?.generation)
        || (!active && manifest.createdAt + ShareLimits.retention <= now())
      {
        try fm.removeItem(at: directory)
        continue
      }
      if !active {
        let original = manifest
        // Heal thumbnails retained by older two-step acquisition code before
        // a preview attachment failed. An active import keeps its ownership.
        let thumbnails = Set(manifest.previews?.compactMap(\.thumbnail) ?? [])
        manifest.files.removeAll { $0.thumbnail && !thumbnails.contains($0.id) }
        Self.releaseForRecovery(&manifest)
        let retained = Set(manifest.files.map(\.id) + manifest.files.filter { !$0.thumbnail }.map { $0.id + ".preview" } + ["manifest.json"])
        let stagedFiles = try fm.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
        if stagedFiles.contains(where: {
          $0.pathExtension == "reservation" && !$0.lastPathComponent.hasPrefix("photo-upload-") && !$0.lastPathComponent.hasPrefix("photo-preview-")
        })
          && !manifest.importFailures.contains("incomplete_import")
        {
          manifest.importFailures.append("incomplete_import")
        }
        for file in stagedFiles {
          if !retained.contains(file.lastPathComponent) { try fm.removeItem(at: file) }
        }
        if manifest != original { try save(manifest) }
      }
      result.append(manifest)
    }
    return result.sorted { $0.createdAt < $1.createdAt }
  }

  private func reservedBytes() throws -> Int {
    try directories().reduce(0) { $0 + (try reservations(in: $1)) }
  }
  private func usedBytes(_ records: [ShareManifest]) throws -> Int {
    var total = try reservedBytes() + 16 * 1024  // descriptor/intents and atomic root writes
    for record in records {
      total += record.bytes + ShareLimits.metadataReservation
      let referenced = Set(record.files.map(\.id) + ["manifest.json"])
      for file in try fm.contentsOfDirectory(
        at: directory(record.id), includingPropertiesForKeys: [.fileSizeKey])
      {
        // Published .preview caches are deliberately outside manifest.files
        // and charged here, even after their reservation has been removed.
        // A killed rename/publish or failed unlink can also leave a complete file
        // outside its manifest. Charge it until ownership reconciliation can
        // remove it. In-progress .part bytes are already covered by reservation.
        if !referenced.contains(file.lastPathComponent) && file.pathExtension != "part"
          && file.pathExtension != "reservation"
        {
          total += try file.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
        }
      }
    }
    return total
  }
  private func reservations(in directory: URL) throws -> Int {
    try fm.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
      .filter { $0.pathExtension == "reservation" }
      .reduce(0) { $0 + (try decode(Int.self, from: $1)) }
  }
  private func readSession() throws -> ShareSession? {
    if fm.fileExists(atPath: root.appendingPathComponent("session.pending.json").path) {
      return nil
    }
    let url = root.appendingPathComponent("session.json")
    return fm.fileExists(atPath: url.path) ? try decode(ShareSession.self, from: url) : nil
  }
  /// A failed credential write removes dispatch authority, while its durable
  /// descriptor intent still permits recovery of existing drafts under the
  /// same identity. New imports require a published, staging-enabled session.
  private func readStagingSession() throws -> ShareSession? {
    let pending = root.appendingPathComponent("session.pending.json")
    return fm.fileExists(atPath: pending.path)
      ? try decode(ShareSession.self, from: pending) : try readSession()
  }
  private func unavailable(_ id: String) -> ShareManifest {
    var record = ShareManifest(
      id: id, createdAt: now(), session: "unavailable",
      text:
        "Saved share metadata is unavailable. Inspect the destination before explicitly discarding this record."
    )
    record.operation.state = .unknown
    record.operation.id = id
    record.importFailures = ["unreadable_manifest"]
    return record
  }
  private func readAll() throws -> [ShareManifest] {
    try directories().map { (try? load($0.lastPathComponent)) ?? unavailable($0.lastPathComponent) }
  }
  private func directories() throws -> [URL] {
    try fm.contentsOfDirectory(
      at: root, includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey]
    )
    .filter {
      guard UUID(uuidString: $0.lastPathComponent) != nil else { return false }
      let values = try $0.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
      return values.isDirectory == true && values.isSymbolicLink != true
    }
  }
  private func directory(_ id: String) throws -> URL {
    guard UUID(uuidString: id) != nil else { throw ShareFailure.invalid }
    let url = root.appendingPathComponent(id)
    if fm.fileExists(atPath: url.path),
      (try url.resourceValues(forKeys: [.isSymbolicLinkKey])).isSymbolicLink == true
    {
      throw ShareFailure.invalid
    }
    return url
  }
  private func load(_ id: String) throws -> ShareManifest {
    let value = try decode(
      ShareManifest.self, from: directory(id).appendingPathComponent("manifest.json"))
    guard [1, 2, 3, 4].contains(value.version), value.id == id,
      value.captionBytes <= ShareLimits.textBytes,
      value.files.count <= ShareLimits.files + 16,
      value.files.allSatisfy({
        UUID(uuidString: $0.id) != nil && $0.bytes >= 0 && $0.bytes <= ShareLimits.batchBytes
          && (value.version >= 2 || ($0.photoSize == nil && $0.photoBytes == nil))
          && ($0.photoBytes.map { $0 >= 0 && $0 <= ShareLimits.batchBytes } ?? true)
          && (($0.photoSize == nil) == ($0.photoBytes == nil))
          && ($0.photoSize == nil || $0.mime.hasPrefix("image/"))
          && (!$0.thumbnail || ($0.photoSize == nil && $0.photoBytes == nil))
          && ($0.caption == nil || (value.version >= 3 && !$0.thumbnail))
          && (value.version < 4 || $0.thumbnail || $0.caption != nil)
          && ($0.thumbnail || $0.operation != nil)
      }),
      (value.previews?.count ?? 0) <= 8
    else { throw ShareFailure.invalid }
    return value.canonicalized()
  }
  private func save(_ manifest: ShareManifest, didPublish: () -> Void = {}) throws {
    try write(
      manifest, to: directory(manifest.id).appendingPathComponent("manifest.json"),
      didPublish: didPublish)
  }
  private func decode<T: Decodable>(_ type: T.Type, from url: URL) throws -> T {
    let fd = open(url.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
    guard fd >= 0 else {
      throw errno == ENOENT ? ShareFailure.missingFile : ShareFailure.unavailable
    }
    defer { close(fd) }
    var info = stat()
    guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG,
      info.st_size <= ShareLimits.manifestBytes, info.st_size >= 0
    else { throw ShareFailure.invalid }
    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: false)
    return try JSONDecoder().decode(type, from: handle.readData(ofLength: Int(info.st_size)))
  }
  private func write<T: Encodable>(_ value: T, to url: URL, didPublish: () -> Void = {}) throws {
    let data = try ShareJSON.encode(value)
    guard data.count <= ShareLimits.manifestBytes else { throw ShareFailure.quota }
    try writeBytes(data, to: url, didPublish: didPublish)
  }
  private func writeBytes(_ data: Data, to url: URL, didPublish: () -> Void = {}) throws {
    let temporary = url.deletingLastPathComponent().appendingPathComponent(
      UUID().uuidString + ".part")
    let fd = open(temporary.path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW, 0o600)
    guard fd >= 0 else { throw ShareFailure.unavailable }
    defer {
      close(fd)
      try? fm.removeItem(at: temporary)
    }
    try protect(temporary)
    try data.withUnsafeBytes { raw in
      var offset = 0
      while offset < data.count {
        let count = Darwin.write(fd, raw.baseAddress!.advanced(by: offset), data.count - offset)
        guard count > 0 else { throw ShareFailure.unavailable }
        offset += count
      }
    }
    guard fsync(fd) == 0, rename(temporary.path, url.path) == 0 else {
      throw ShareFailure.unavailable
    }
    // Rename publishes the reference even if the subsequent directory sync
    // fails. Import rollback must preserve bytes already named by metadata.
    didPublish()
    let directory = open(url.deletingLastPathComponent().path, O_RDONLY | O_NOFOLLOW)
    guard directory >= 0 else { throw ShareFailure.unavailable }
    defer { close(directory) }
    guard fsync(directory) == 0 else { throw ShareFailure.unavailable }
  }
  private func protect(_ url: URL) throws {
    var target = url
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try target.setResourceValues(values)
    #if os(iOS)
      try fm.setAttributes(
        [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
        ofItemAtPath: url.path)
    #endif
  }
}
