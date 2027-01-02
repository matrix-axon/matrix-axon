import Foundation
import os

public final class ShareCancellation {
  private let lock = NSLock()
  private var cancelled = false
  public init() {}
  public func cancel() {
    lock.lock()
    cancelled = true
    lock.unlock()
  }
  public func check() throws {
    lock.lock()
    defer { lock.unlock() }
    if cancelled { throw ShareFailure.cancelled }
  }
}

/// One app preview at a time, independently of upload slots. Registration and
/// cancellation share a lock so cancellation can precede worker startup.
public final class SharePreviewRequests {
  private let lock = NSLock()
  private var requests: [String: ShareCancellation] = [:]
  public init() {}
  public func begin(_ id: String) throws -> ShareCancellation {
    guard UUID(uuidString: id) != nil else { throw ShareFailure.invalid }
    lock.lock()
    defer { lock.unlock() }
    guard requests.isEmpty else { throw ShareFailure.previewBusy }
    let cancellation = ShareCancellation()
    requests[id] = cancellation
    return cancellation
  }
  public func cancel(_ id: String? = nil) {
    lock.lock()
    defer { lock.unlock() }
    if let id {
      requests[id]?.cancel()
    } else {
      for request in requests.values { request.cancel() }
    }
  }
  public func finish(_ id: String) {
    lock.lock()
    defer { lock.unlock() }
    requests.removeValue(forKey: id)
  }
}

/// Pure intake normalization. Different representations of one URL are folded
/// together; substantive accompanying text is retained without fetching it.
public enum TextShare {
  private static let linkExpression = try! NSRegularExpression(
    pattern: "(?:https?://|matrix:)[^\\s\u{feff}<>\"]+")
  private static let portableURLCharacters = CharacterSet(
    charactersIn:
      "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~:/?#[]@!$&'()*+,;=%")
  private static let invalidPercent = try! NSRegularExpression(pattern: "%(?![0-9A-Fa-f]{2})")
  public static func previewField(_ value: String?, limit: Int) -> String? {
    guard let value, value.utf16.count <= limit else { return nil }
    let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.isEmpty || trimmed.utf16.count > limit ? nil : trimmed
  }
  public static func normalize(text: [String], urls: [String], allowEmpty: Bool = false) throws
    -> String
  {
    guard text.count <= 32, urls.count <= 32 else { throw ShareFailure.quota }
    var pieces: [String] = []
    for part in text where !part.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
      guard part.utf8.count <= ShareLimits.textBytes else { throw ShareFailure.quota }
      if !pieces.contains(part) { pieces.append(part) }
    }
    pieces = pieces.enumerated().filter { index, part in
      let trimmed = part.trimmingCharacters(in: .whitespacesAndNewlines)
      guard validURL(trimmed) else { return true }
      // Prefer accompanying prose; among equivalent URL-only representations,
      // retain the first rather than allowing each to remove the other.
      return !pieces.enumerated().contains { otherIndex, other in
        otherIndex != index && matchedLink(trimmed, in: other) != nil
          && (otherIndex < index
            || !validURL(other.trimmingCharacters(in: .whitespacesAndNewlines)))
      }
    }.map(\.element)
    var result = pieces.joined(separator: "\n\n")
    for url in urls {
      guard validURL(url) else { throw ShareFailure.invalid }
      if matchedLink(url, in: result) == nil {
        result += (result.isEmpty ? "" : "\n\n") + url
      }
    }
    guard result.utf8.count <= ShareLimits.textBytes else { throw ShareFailure.quota }
    guard allowEmpty || !result.isEmpty else { throw ShareFailure.invalid }
    return result
  }

  public static func validURL(_ raw: String) -> Bool {
    guard raw.utf16.count <= 4096,
      let url = URLComponents(string: raw),
      ["http", "https"].contains(url.scheme), let host = url.host, !host.isEmpty,
      url.user == nil, url.password == nil,
      raw.rangeOfCharacter(from: .whitespacesAndNewlines.union(.controlCharacters)) == nil
    else { return false }
    return true
  }
  /// Static eligibility only; DNS and redirect/image addresses are checked
  /// again by the restricted transport immediately before every connection.
  /// A Matrix link passes this check. The sender exclusion is `isMatrixLink`,
  /// applied beside it (ADR 0138 § 1), so the shared fixture still describes
  /// this function alone.
  public static func devicePreviewURL(_ raw: String) -> Bool {
    guard previewURL(raw), let url = URL(string: raw) else { return false }
    return (try? PreviewNetwork.validate(url)) != nil
  }
  /// Whether `raw` is a Matrix link (ADR 0138 § 1): any `matrix:` URI, and any
  /// `https` URL whose origin is `https://matrix.to`. The same test as
  /// `isMatrixLink` in `matrix-to.ts`. `URL.host` is that origin's host:
  /// percent-decoded, IDNA (punycode), trailing dot kept. Foundation does not
  /// lowercase it, and it reports an explicit port 443, which the origin omits.
  public static func isMatrixLink(_ raw: String) -> Bool {
    if raw.range(of: #"^matrix:"#, options: [.regularExpression, .caseInsensitive]) != nil {
      return true
    }
    guard let url = URL(string: raw), url.scheme?.lowercased() == "https",
      url.host?.lowercased() == "matrix.to", url.port == nil || url.port == 443
    else { return false }
    return true
  }
  /// Links the sender may build a card for, in text order. A Matrix link
  /// passes `devicePreviewURL` and is left out: its card is the recipient's
  /// to build.
  public static func senderPreviewLinks(_ text: String) -> [String] {
    links(text).filter { devicePreviewURL($0) && !isMatrixLink($0) }
  }
  public static func previewURL(_ raw: String) -> Bool {
    validURL(raw) && URLComponents(string: raw)?.scheme == "https"
      && raw.rangeOfCharacter(from: portableURLCharacters.inverted) == nil
      && invalidPercent.firstMatch(in: raw, range: NSRange(location: 0, length: raw.utf16.count))
        == nil
  }
  static func matchedLink(_ raw: String, in text: String) -> String? {
    let canonical = PreviewContract.canonicalURL(raw) ?? raw
    return links(text).first { (PreviewContract.canonicalURL($0) ?? $0) == canonical }
  }

  public static func links(_ text: String) -> [String] {
    linkCandidates(text).filter(validURL)
  }
  /// Every bare link the scanner finds, before the http(s) check. A `matrix:`
  /// URI stays in this list and is dropped by `links`.
  private static func linkCandidates(_ text: String) -> [String] {
    let value = text as NSString
    return linkExpression.matches(in: text, range: NSRange(location: 0, length: value.length))
      .map {
        value.substring(with: $0.range).trimmingCharacters(
          in: CharacterSet(charactersIn: ".,;:!?)]'\""))
      }
  }
  /// Whether `text` has a link and every link is a Matrix link. The decision
  /// follows the body, not which cards happen to be staged (ADR 0138 § 1).
  private static func matrixLinksOnly(_ text: String) -> Bool {
    let found = linkCandidates(text).filter { isMatrixLink($0) || validURL($0) }
    return !found.isEmpty && found.allSatisfy(isMatrixLink)
  }

  public static func wire(
    _ manifest: ShareManifest, reserveImages: Bool = false
  ) -> [String: Any] {
    // A Matrix link's card is the recipient's (ADR 0138 § 1). A body whose
    // only links are Matrix links omits the field, staged card or not, so
    // other clients are not told to skip building their own. Any other body
    // sends the remaining cards, or an empty list when it has none.
    let kept = (manifest.previews ?? []).filter { !isMatrixLink($0.matched_url) }
    if matrixLinksOnly(manifest.text) {
      return ["body": manifest.text]
    }
    let previews: [[String: Any]] = kept.map { preview in
      var entry: [String: Any] = ["matched_url": preview.matched_url]
      entry["title"] = preview.title
      entry["description"] = preview.description
      entry["site_name"] = preview.site_name
      entry["image_upload_id"] =
        reserveImages && preview.thumbnail != nil
        ? "00000000-0000-4000-8000-000000000001" : preview.image_upload_id
      return entry
    }
    return ["body": manifest.text, "url_previews": previews]
  }

  public static func photoWire(_ file: ShareFile, uploadId: String = "00000000-0000-4000-8000-000000000001") -> [String: Any] {
    ["upload_id": uploadId, "caption": file.caption ?? "", "url_previews": []]
  }

  public static func validation(_ manifest: ShareManifest) -> String? {
    let manifest = manifest.canonicalized()
    let photos = manifest.files.filter { !$0.thumbnail }
    let media = !photos.isEmpty
    guard manifest.captionBytes <= ShareLimits.textBytes else { return "text_too_large" }
    guard media || !manifest.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
      return "empty_text"
    }
    for preview in manifest.previews ?? [] {
      if (preview.title?.utf16.count ?? 0) > 300 { return "preview_title_too_large" }
      if (preview.description?.utf16.count ?? 0) > 1000 { return "preview_description_too_large" }
      if (preview.site_name?.utf16.count ?? 0) > 120 { return "preview_site_name_too_large" }
    }
    if manifest.hasMessage {
      if let failure = PreviewContract.check(wire(manifest, reserveImages: true), media: false) { return failure }
    }
    for photo in photos {
      if let failure = PreviewContract.check(photoWire(photo), media: true) { return failure }
    }
    return nil
  }

  public static func definiteRejection(status: Int, code: String?) -> Bool {
    let codes = [
      400: ["bad_request"], 401: ["unauthorized"], 403: ["forbidden"],
      404: ["not_found"], 413: ["event_too_large", "preview_too_large", "payload_too_large"],
    ]
    return code.map { codes[status]?.contains($0) == true } ?? false
  }
}

public struct ShareAccount: Decodable, Equatable {
  public let account_id: String
  public let user_id: String
  public let state: String
}

public struct ShareDestination: Decodable, Equatable {
  public let account_id: String
  public let account_user_id: String
  public let room_id: String
  public let name: String?
  public let canonical_alias: String?
  public let display_name: String?
  public let room_type: String?
  public var title: String { name ?? canonical_alias ?? display_name ?? room_id }
}

public enum SharePreviewImageState: String {
  case ready, absent, unavailable
}

public enum SharePreviewFallback: String, Error, CaseIterable {
  case unsupported, disabled, timeout, unavailable, busy
  case noMetadata = "no_metadata"

  public var explanation: String {
    switch self {
    case .unsupported: return "Your homeserver does not support this preview lookup."
    case .disabled: return "Your homeserver has disabled URL previews."
    case .timeout: return "The homeserver's preview lookup timed out."
    case .unavailable: return "The homeserver could not retrieve a preview for this URL."
    case .busy: return "The preview service is busy or rate limited. Wait before retrying."
    case .noMetadata: return "The homeserver returned no usable preview metadata for this URL."
    }
  }
}

/// All methods run on the extension's serial worker. The store's cross-process
/// owner/revision fences protect each checkpoint; network waits never hold it.
public final class TextShareSender {
  private static let log = Logger(subsystem: "org.matrixaxon.axon", category: "share-sender")
  /// Spaces, and rooms that only hold image packs: `PACK_ROOM_TYPES` in
  /// `src/stores/room-list.ts` (ADR 0156 section 2).
  private static let hiddenRoomTypes: Set<String> = [
    "m.space", "com.beeper.image_pack", "m.image_pack", "fi.mau.msc2545.image_pack",
  ]
  public typealias Request = (ShareSession, String, String, String, Data?, URL?, String?, Int)
    throws -> (Int, Data)
  private let store: ShareStore
  private let credential: () throws -> (ShareSession, String)
  private let request: Request
  private let cancellation: ShareCancellation
  public init(
    store: ShareStore, credential: @escaping () throws -> (ShareSession, String),
    cancellation: ShareCancellation = ShareCancellation(), request: @escaping Request
  ) {
    self.store = store
    self.credential = credential
    self.request = request
    self.cancellation = cancellation
  }
  private func call(
    _ manifest: ShareManifest, _ path: String, method: String = "GET", body: Data? = nil,
    file: URL? = nil, mime: String? = nil, limit: Int = 2 * 1024 * 1024
  ) throws -> (Int, Data) {
    let (session, token) = try authorize(manifest)
    return try request(session, token, path, method, body, file, mime, limit)
  }
  private func authorize(_ manifest: ShareManifest) throws -> (ShareSession, String) {
    try cancellation.check()
    try store.checkTransport()
    let (session, token) = try credential()
    guard manifest.session == session.generation else { throw ShareFailure.stale }
    _ = try store.owned(manifest.id, owner: manifest.owner ?? "", account: manifest.accountId)
    return (session, token)
  }
  private func object(_ response: (Int, Data)) throws -> [String: Any] {
    guard (200..<300).contains(response.0),
      let envelope = try JSONSerialization.jsonObject(with: response.1) as? [String: Any],
      let data = envelope["data"] as? [String: Any]
    else { throw response.0 == 401 ? ShareFailure.authentication : ShareFailure.unavailable }
    return data
  }
  public func destinations(_ manifest: ShareManifest, selectedAccountOnly: Bool = false) throws
    -> [ShareDestination]
  {
    var path = "/v1/rooms"
    if selectedAccountOnly {
      guard let account = manifest.accountId, UUID(uuidString: account) != nil else {
        throw ShareFailure.invalid
      }
      path += "?account_id=" + account
    }
    let rooms: [ShareDestination] = try list(manifest, path, limit: ShareLimits.roomListBytes)
    return rooms.filter { !Self.hiddenRoomTypes.contains($0.room_type ?? "") }
  }
  /// Accounts are independent of rooms: an active account can have no joined
  /// rooms, and logged-out accounts must not be offered as sending identities.
  public func accounts(_ manifest: ShareManifest) throws -> [ShareAccount] {
    let accounts: [ShareAccount] = try list(manifest, "/v1/accounts", limit: 2 * 1024 * 1024)
    guard Set(accounts.map(\.account_id)).count == accounts.count,
      accounts.allSatisfy({
        UUID(uuidString: $0.account_id) != nil && !$0.user_id.isEmpty
          && ["active", "deactivated", "deleting"].contains($0.state)
      })
    else {
      Self.log.error("share_accounts_invalid_response")
      throw ShareFailure.invalidResponse
    }
    return accounts.filter { $0.state == "active" }
  }
  private struct ListEnvelope<Item: Decodable>: Decodable { var data: [Item] }
  private func list<Item: Decodable>(_ manifest: ShareManifest, _ path: String, limit: Int) throws
    -> [Item]
  {
    let response = try call(manifest, path, limit: limit)
    guard response.0 == 200 else {
      if response.0 == 401 { throw ShareFailure.authentication }
      throw ShareRequestFailure(status: response.0)
    }
    do {
      return try JSONDecoder().decode(ListEnvelope<Item>.self, from: response.1).data
    } catch {
      // Never log the decoder's description: it may quote response content.
      Self.log.error("share_list_invalid_response bytes=\(response.1.count)")
      throw ShareFailure.invalidResponse
    }
  }
  private func accountPath(_ manifest: ShareManifest) throws -> String {
    guard let account = manifest.accountId, UUID(uuidString: account) != nil else {
      throw ShareFailure.invalid
    }
    return "/v1/accounts/" + account
  }
  public func generate(
    _ input: ShareManifest, url: String,
    imageState: (SharePreviewImageState) -> Void = { _ in }
  ) throws -> ShareManifest {
    guard TextShare.links(input.text).contains(url), !TextShare.isMatrixLink(url),
      (input.previews?.count ?? 0) < 8
        || input.previews?.contains(where: { $0.matched_url == url }) == true
    else { throw ShareFailure.invalid }
    let path = try accountPath(input)
    let response = try call(
      input, path + "/link-previews/generate", method: "POST", body: ShareJSON.encode(["url": url]),
      mime: "application/json")
    let data = try object(response)
    guard PreviewContract.validateWire(data, schema: "GeneratedPreviewDto") else {
      throw ShareFailure.invalidResponse
    }
    if let status = data["status"] as? String, let fallback = SharePreviewFallback(rawValue: status)
    {
      Self.log.info("share_preview_fallback status=\(fallback.rawValue, privacy: .public)")
      throw fallback
    }
    guard data["status"] as? String == "ready", let wire = data["preview"] as? [String: Any],
      wire["matched_url"] as? String == url
    else { throw ShareFailure.invalidResponse }
    guard let state = (data["thumbnail_status"] as? String).flatMap(SharePreviewImageState.init),
      (state == .ready) == (wire["image_upload_id"] as? String != nil)
    else { throw ShareFailure.invalidResponse }
    Self.log.info("share_generated_preview image=\(state.rawValue, privacy: .public)")
    var preview = SharePreview(
      matched_url: url, title: wire["title"] as? String,
      description: wire["description"] as? String, site_name: wire["site_name"] as? String,
      image_upload_id: wire["image_upload_id"] as? String, provenance: "generated")
    if let upload = preview.image_upload_id {
      guard UUID(uuidString: upload) != nil else { throw ShareFailure.invalid }
      let image = try call(input, path + "/media/uploads/" + upload + "/preview")
      guard image.0 == 200 else { throw ShareFailure.unavailable }
      let mime = Self.imageMime(image.1)
      let retained = try store.importThumbnail(
        input.id, owner: input.owner!, data: image.1, mime: mime, preview: preview)
      imageState(.ready)
      return retained
    }
    preview.image_upload_id = nil
    var next = input
    next.previews = (next.previews ?? []).filter { $0.matched_url != url } + [preview]
    let saved = try store.update(next)
    imageState(state)
    return saved
  }
  public static func imageMime(_ data: Data) -> String {
    if data.starts(with: [137, 80, 78, 71]) { return "image/png" }
    if data.starts(with: [255, 216, 255]) { return "image/jpeg" }
    return "image/webp"
  }
  public func send(_ input: ShareManifest, checkpoint: (ShareManifest) -> Void = { _ in }) throws
    -> ShareManifest
  {
    let attachments = input.files.filter { !$0.thumbnail }
    guard !input.completed, (!input.hasMessage || [.ready, .sent].contains(input.operation.state)), input.importFailures.isEmpty,
      let room = input.roomId, TextShare.validation(input) == nil,
      attachments.allSatisfy({
        $0.mime.hasPrefix("image/")
          && $0.operation.map { [.ready, .uploaded, .sent].contains($0.state) } == true
      })
    else { throw ShareFailure.invalid }
    let path = try accountPath(input)
    guard
      try destinations(input, selectedAccountOnly: true).contains(where: {
        $0.account_id == input.accountId && $0.room_id == room
      })
    else { throw ShareFailure.stale }
    var next = input
    if next.hasMessage && next.operation.state != .sent {
      next = try uploadPreviews(next, path: path, checkpoint: checkpoint)
      let body = try JSONSerialization.data(
        withJSONObject: TextShare.wire(next), options: [.sortedKeys, .withoutEscapingSlashes])
      next = try dispatch(next, path: path, room: room, body: body, file: nil, checkpoint: checkpoint)
      checkpoint(next)
      if next.operation.state != .sent { return next }
    }
    if attachments.isEmpty { return next }
    for attachment in attachments {
      try cancellation.check()
      if attachment.operation?.state == .sent { continue }
      var operation = next.files.first { $0.id == attachment.id }!.operation!
      operation.state = .uploading
      operation.failure = nil
      operation.uploadId = nil
      next = try save(operation, in: next, file: attachment.id)
      checkpoint(next)
      do {
        let uploaded = try store.withUploadFile(
          next.id, file: attachment.id, owner: next.owner!, cancellation: cancellation
        ) { url, file in
          let name = file.name.addingPercentEncoding(withAllowedCharacters: .alphanumerics)!
          return try self.object(
            self.call(
              next, path + "/media/uploads?kind=image&filename=" + name,
              method: "POST", file: url, mime: file.mime))
        }
        guard let id = uploaded["upload_id"] as? String, UUID(uuidString: id) != nil else {
          throw ShareFailure.invalidResponse
        }
        operation.state = .uploaded
        operation.uploadId = id
      } catch {
        // Uploads do not send a message. Their failure is safe to retry,
        // including when a handle was created but its response was lost.
        operation.state = .failed
        operation.failure = "upload_failed"
        next = try save(operation, in: next, file: attachment.id)
        checkpoint(next)
        throw error
      }
      next = try save(operation, in: next, file: attachment.id)
      checkpoint(next)
      let wire = TextShare.photoWire(attachment, uploadId: operation.uploadId!)
      guard PreviewContract.check(wire, media: true) == nil else { throw ShareFailure.invalid }
      let body = try JSONSerialization.data(
        withJSONObject: wire, options: [.sortedKeys, .withoutEscapingSlashes])
      next = try dispatch(
        next, path: path, room: room, body: body, file: attachment.id, checkpoint: checkpoint)
      if next.files.first(where: { $0.id == attachment.id })?.operation?.state != .sent { break }
    }
    return next
  }

  private func uploadPreviews(
    _ input: ShareManifest, path: String, checkpoint: (ShareManifest) -> Void
  ) throws -> ShareManifest {
    var next = input
    // Explicit sends always restore a fresh account-owned handle from retained
    // bytes. Neither handle expiry nor a missing copy triggers regeneration.
    for index in (next.previews ?? []).indices {
      let preview = next.previews![index]
      // A Matrix card is not part of the send. Skipping it here also skips
      // the missing-file failure below, so a stale card cannot fail the
      // message or upload a thumbnail the recipient will not use.
      if TextShare.isMatrixLink(preview.matched_url) { continue }
      if let thumbnail = preview.thumbnail {
        let uploaded = try store.withVerifiedFile(next.id, file: thumbnail, owner: next.owner!) {
          url, file in
          try self.object(
            self.call(
              next, path + "/media/uploads?kind=image&filename=preview", method: "POST", file: url,
              mime: file.mime))
        }
        guard let upload = uploaded["upload_id"] as? String, UUID(uuidString: upload) != nil else {
          throw ShareFailure.invalid
        }
        next.previews![index].image_upload_id = upload
        next = try store.update(next)
        checkpoint(next)
      } else if preview.image_upload_id != nil {
        throw ShareFailure.missingFile
      }
    }
    return next
  }

  private func save(_ operation: ShareOperation, in input: ShareManifest, file: String?) throws
    -> ShareManifest
  {
    var next = input
    if let file {
      guard let index = next.files.firstIndex(where: { $0.id == file }) else {
        throw ShareFailure.missingFile
      }
      next.files[index].operation = operation
    } else {
      next.operation = operation
    }
    return try store.update(next)
  }

  private func dispatch(
    _ input: ShareManifest, path: String, room: String, body: Data, file: String?,
    checkpoint: (ShareManifest) -> Void
  ) throws -> ShareManifest {
    var next = input
    var operation =
      file.flatMap { id in input.files.first { $0.id == id }?.operation } ?? input.operation
    // Validate credentials before persisting dispatch intent, then recheck the
    // session/owner immediately before the outbound request as well.
    _ = try authorize(next)
    operation.state = .dispatching
    next = try save(operation, in: next, file: file)
    checkpoint(next)
    let authority: (ShareSession, String)
    do { authority = try authorize(next) } catch {
      operation.state = .failed
      operation.failure = "pre_dispatch_validation"
      return try save(operation, in: next, file: file)
    }
    do {
      let encodedRoom = room.addingPercentEncoding(withAllowedCharacters: .alphanumerics)!
      let response = try request(
        authority.0, authority.1,
        path + "/rooms/" + encodedRoom + (file == nil ? "/send" : "/send-media"), "POST", body, nil,
        "application/json", 256 * 1024)
      let envelope = (try? JSONSerialization.jsonObject(with: response.1)) as? [String: Any]
      let data = envelope?["data"] as? [String: Any]
      if response.0 == 200, let event = data?["event_id"] as? String, !event.isEmpty {
        operation.state = .sent
        operation.eventId = event
      } else {
        let code = (envelope?["error"] as? [String: Any])?["code"] as? String
        operation.state =
          TextShare.definiteRejection(status: response.0, code: code) ? .failed : .unknown
        operation.failure =
          operation.state == .failed ? (code ?? "definite_rejection") : "unconfirmed_dispatch"
      }
    } catch {
      // These adapter failures occur before URLSession resumes a task. A
      // timeout/unavailable response after resume remains ambiguous.
      let rejectedBeforeDispatch =
        (error as? ShareFailure).map {
          [ShareFailure.authentication, .httpsRequired, .invalid, .busy, .cancelled].contains($0)
        } ?? false
      operation.state = rejectedBeforeDispatch ? .failed : .unknown
      operation.failure =
        rejectedBeforeDispatch ? "pre_dispatch_validation" : "unconfirmed_dispatch"
    }
    // A failed completion write deliberately leaves the dispatch breadcrumb.
    return try save(operation, in: next, file: file)
  }
}
