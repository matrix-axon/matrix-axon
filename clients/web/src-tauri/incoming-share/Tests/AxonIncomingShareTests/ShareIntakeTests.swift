#if os(iOS)
  import CoreImage
  import Foundation
  import ImageIO
  import LinkPresentation
  import Network
  import UIKit
  import UniformTypeIdentifiers
  import XCTest

  @testable import AxonIncomingShare

  final class ShareIntakeTests: XCTestCase {
    private final class TrackedPhoto: NSItemProvider {
      var loads = 0
      init(source: URL?) {
        super.init()
        suggestedName = "IMG_1234"
        registerFileRepresentation(forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all) { [weak self] complete in
          self?.loads += 1
          complete(source, false, source == nil ? NSError(domain: "fixture", code: 1) : nil)
          return Progress(totalUnitCount: 1)
        }
      }
    }
    func testPhotoFailureStopsRemainingProvidersAndOverLimitSelectionCopiesNothing() throws {
      let source = root.appendingPathComponent("source.png")
      try PhotoFixture.write(source)
      let failed = TrackedPhoto(source: nil)
      let untouched = TrackedPhoto(source: source)
      let item = NSExtensionItem()
      item.attachments = [failed, untouched]
      let draft = try ShareIntake.importItems([item], store: store)
      XCTAssertFalse(draft.importFailures.isEmpty)
      XCTAssertEqual(failed.loads, 1)
      XCTAssertEqual(untouched.loads, 0)
      XCTAssertTrue(draft.files.isEmpty)
      let over = NSExtensionItem()
      over.attachments = (0..<11).map { _ in untouched }
      let overDraft = try ShareIntake.importItems([over], store: store)
      XCTAssertTrue(overDraft.importFailures.contains("too_many_photos"))
      XCTAssertEqual(untouched.loads, 0)
      let single = NSExtensionItem()
      single.attachments = [untouched]
      let imported = try ShareIntake.importItems([single], store: store)
      XCTAssertEqual(imported.files.first?.name, "IMG_1234.png")
      XCTAssertEqual(untouched.loads, 1)
    }

    /// What a share extension receives for a UIImage activity item, as
    /// measured on the iOS 26 simulator: only abstract public.image, whose file
    /// representation is UIKit's keyed archive (bplist00), while the older
    /// public item reader returns the UIImage itself.
    private final class InMemoryImage: NSItemProvider {
      let image: UIImage
      private(set) var itemLoads = 0
      init(_ image: UIImage, archive: URL, archiving archived: UIImage? = nil) throws {
        self.image = image
        super.init()
        try NSKeyedArchiver.archivedData(
          withRootObject: archived ?? image, requiringSecureCoding: true
        ).write(to: archive)
        registerFileRepresentation(
          forTypeIdentifier: UTType.image.identifier, fileOptions: [], visibility: .all
        ) { complete in
          complete(archive, false, nil)
          return nil
        }
      }
      override func loadItem(
        forTypeIdentifier typeIdentifier: String, options: [AnyHashable: Any]? = nil,
        completionHandler: NSItemProvider.CompletionHandler? = nil
      ) {
        itemLoads += 1
        completionHandler?(typeIdentifier == UTType.image.identifier ? image : nil, nil)
      }
    }
    /// A file-backed photo that offers the older item reader too, and counts it.
    private final class FilePhotoWithItemReader: NSItemProvider {
      private(set) var itemLoads = 0
      init(_ source: URL) {
        super.init()
        registerFileRepresentation(
          forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
        ) { complete in
          complete(source, false, nil)
          return nil
        }
      }
      override func loadItem(
        forTypeIdentifier typeIdentifier: String, options: [AnyHashable: Any]? = nil,
        completionHandler: NSItemProvider.CompletionHandler? = nil
      ) {
        itemLoads += 1
        completionHandler?(UIImage(), nil)
      }
    }
    private func inMemoryImageProvider(_ image: UIImage) throws -> NSItemProvider {
      try InMemoryImage(image, archive: root.appendingPathComponent(UUID().uuidString))
    }
    private func stagedPNGs() throws -> Set<String> {
      Set(
        try FileManager.default.contentsOfDirectory(atPath: NSTemporaryDirectory())
          .filter { $0.hasSuffix(".png") })
    }
    private func card(width: Int, height: Int) -> UIImage {
      let format = UIGraphicsImageRendererFormat()
      format.scale = 1
      return UIGraphicsImageRenderer(
        size: CGSize(width: width, height: height), format: format
      ).image { context in
        UIColor.systemPurple.setFill()
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
      }
    }
    func testInMemoryUIImageStagesAsPNGPhoto() throws {
      let item = NSExtensionItem()
      item.attachments = [try inMemoryImageProvider(card(width: 37, height: 61))]
      let draft = try ShareIntake.importItems([item], store: store)
      XCTAssertEqual(draft.importFailures, [])
      XCTAssertEqual(draft.files.count, 1)
      XCTAssertEqual(draft.files.first?.mime, "image/png")
      XCTAssertEqual(draft.files.first?.name, "image.png")
      // The encoded PNG was staged in the share's protected directory and
      // removed after the copy; only the manifest's own files remain.
      let staged = try FileManager.default.contentsOfDirectory(
        atPath: root.appendingPathComponent(draft.id).path)
      XCTAssertEqual(staged.filter { $0.hasPrefix("scratch-") }, [])
    }
    func testPocketCastsLinkAndCardImportTogether() throws {
      // Pocket Casts shares an NSURL and a rendered UIImage, each behind a
      // pass-through UIActivityItemSource: two providers on one item.
      let link = NSItemProvider(
        object: URL(string: "https://pca.st/episode/00000000-0000-0000-0000-000000000000")!
          as NSURL)
      let item = NSExtensionItem()
      item.attachments = [try inMemoryImageProvider(card(width: 37, height: 61)), link]
      let draft = try ShareIntake.importItems([item], store: store)
      XCTAssertEqual(draft.importFailures, [])
      XCTAssertEqual(draft.text, "https://pca.st/episode/00000000-0000-0000-0000-000000000000")
      XCTAssertEqual(draft.files.filter { !$0.thumbnail }.map(\.mime), ["image/png"])
    }
    func testInMemoryImagePNGKeepsOrientationAndPixelSize() throws {
      let base = card(width: 40, height: 10)
      let rotated = UIImage(cgImage: base.cgImage!, scale: 2, orientation: .right)
      let target = root.appendingPathComponent("rotated.png")
      try ShareIntake.writePNG(rotated, to: target)
      let source = try XCTUnwrap(CGImageSourceCreateWithURL(target as CFURL, nil))
      XCTAssertEqual(CGImageSourceGetType(source) as String?, UTType.png.identifier)
      let properties = try XCTUnwrap(
        CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any])
      XCTAssertEqual(properties[kCGImagePropertyPixelWidth] as? Int, 10)
      XCTAssertEqual(properties[kCGImagePropertyPixelHeight] as? Int, 40)
    }
    func testOversizedInMemoryImageIsAQuotaFailureAndStagesNothing() throws {
      // CIImage-backed, so nothing is rasterised unless the budget allows it;
      // it has no CGImage, so the draw counts a second raster.
      let side = 4000
      XCTAssertGreaterThan(side * side * 2, ShareLimits.decodedImagePixels)
      let huge = UIImage(
        ciImage: CIImage(color: .red).cropped(to: CGRect(x: 0, y: 0, width: side, height: side)))
      let target = root.appendingPathComponent("huge.png")
      XCTAssertThrowsError(try ShareIntake.writePNG(huge, to: target)) {
        XCTAssertEqual($0 as? ShareFailure, .quota)
      }
      XCTAssertFalse(FileManager.default.fileExists(atPath: target.path))
      let before = try stagedPNGs()
      let provider = try InMemoryImage(
        huge, archive: root.appendingPathComponent(UUID().uuidString),
        archiving: card(width: 4, height: 4))
      let item = NSExtensionItem()
      item.attachments = [provider]
      let draft = try ShareIntake.importItems([item], store: store)
      XCTAssertEqual(provider.itemLoads, 1)
      XCTAssertEqual(draft.importFailures, ["quota"])
      XCTAssertTrue(draft.files.isEmpty)
      XCTAssertEqual(try stagedPNGs(), before)
    }
    /// A sender's image reporting a size no raster could have.
    private final class ReportedSize: UIImage {
      var reported = CGSize.zero
      override var size: CGSize { reported }
    }
    func testNonFiniteOrHugeInMemoryImageIsInvalidRatherThanATrap() {
      for size in [
        CGSize(width: CGFloat.infinity, height: 1), CGSize(width: 1, height: CGFloat.nan),
        CGSize(width: CGFloat(1e300), height: 1),
      ] {
        let image = ReportedSize()
        image.reported = size
        XCTAssertThrowsError(
          try ShareIntake.writePNG(image, to: root.appendingPathComponent("size.png")), "\(size)"
        ) { XCTAssertEqual($0 as? ShareFailure, .invalid) }
      }
    }
    func testRecognisedImageThatFailsAPhotoCheckNeverUsesTheItemReader() throws {
      // ImageIO recognises this PNG, but it is wider than a photo may be.
      let wide = root.appendingPathComponent("wide.png")
      try PhotoFixture.write(wide, width: 70_000, height: 1)
      let provider = FilePhotoWithItemReader(wide)
      let item = NSExtensionItem()
      item.attachments = [provider]
      let draft = try ShareIntake.importItems([item], store: store)
      XCTAssertEqual(draft.importFailures, ["invalid"])
      XCTAssertTrue(draft.files.isEmpty)
      XCTAssertEqual(provider.itemLoads, 0)
    }

    private final class OversizedAttributedText: NSAttributedString {
      private(set) var readString = false
      override init() { super.init() }
      required init?(coder: NSCoder) { return nil }
      override var length: Int { ShareLimits.textBytes + 1 }
      override var string: String { readString = true; return "oversized" }
      override func attributes(at location: Int, effectiveRange range: NSRangePointer?)
        -> [NSAttributedString.Key: Any] {
        range?.pointee = NSRange(location: 0, length: length)
        return [:]
      }
    }
    private final class OversizedItem: NSExtensionItem {
      let content = OversizedAttributedText()
      override var attributedContentText: NSAttributedString? {
        get { content }
        set { }
      }
    }
    private final class MetadataAndURLProvider: NSItemProvider {
      let metadata: LPLinkMetadata
      init(metadata: LPLinkMetadata) {
        self.metadata = metadata
        super.init()
        registerObject(metadata.originalURL! as NSURL, visibility: .all)
      }
      override func loadItem(
        forTypeIdentifier typeIdentifier: String,
        options: [AnyHashable: Any]? = nil,
        completionHandler: NSItemProvider.CompletionHandler? = nil
      ) {
        completionHandler?(metadata, nil)
      }
    }
    private final class StringProvider: NSItemProvider {
      var offeredFile: URL?
      override func loadFileRepresentation(
        forTypeIdentifier typeIdentifier: String,
        completionHandler: @escaping (URL?, Error?) -> Void
      ) -> Progress {
        completionHandler(
          offeredFile, offeredFile == nil ? NSError(domain: "synthetic", code: 1) : nil)
        return Progress(totalUnitCount: 1)
      }
    }
    private var root: URL!
    private var store: ShareStore!
    private let link = "https://example.org/"
    private var png: Data {
      Data(
        base64Encoded:
          "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aH1sAAAAASUVORK5CYII="
      )!
    }
    override func setUpWithError() throws {
      root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
      store = try ShareStore(root: root)
      try store.publish(
        ShareSession(
          installation: "test", server: "https://axon.example", credentialAvailable: true,
          expiresAt: nil), credential: {})
    }
    override func tearDownWithError() throws { try FileManager.default.removeItem(at: root) }
    func testOversizedAttributedTextIsRejectedBeforeReadingItsString() throws {
      let item = OversizedItem()
      XCTAssertThrowsError(try ShareIntake.importItems([item], store: store)) {
        XCTAssertEqual($0 as? ShareFailure, .quota)
      }
      XCTAssertFalse(item.content.readString)
      XCTAssertTrue(try store.list().isEmpty)
    }
    func testAttributedTextChecksUTF8BudgetAndPreservesBoundaryValue() throws {
      for text in [String(repeating: "x", count: ShareLimits.textBytes + 1),
                   String(repeating: "é", count: ShareLimits.textBytes / 2 + 1)] {
        let item = NSExtensionItem()
        item.attributedContentText = NSAttributedString(string: text)
        XCTAssertThrowsError(try ShareIntake.importItems([item], store: store)) {
          XCTAssertEqual($0 as? ShareFailure, .quota)
        }
        XCTAssertTrue(try store.list().isEmpty)
      }
      let text = String(repeating: "é", count: ShareLimits.textBytes / 2)
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: text)
      XCTAssertEqual(try ShareIntake.importItems([item], store: store).text, text)
    }
    func testSuppliedPublicMetadataWinsOverAnAvailableURLReader() async throws {
      let metadata = LPLinkMetadata()
      metadata.originalURL = URL(string: link)
      metadata.title = "Source title"
      let image = NSItemProvider()
      let data = png
      image.registerDataRepresentation(forTypeIdentifier: UTType.png.identifier, visibility: .all) {
        completion in
        completion(data, nil)
        return nil
      }
      metadata.imageProvider = image
      let provider = MetadataAndURLProvider(metadata: metadata)
      XCTAssertTrue(provider.canLoadObject(ofClass: NSURL.self))
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertEqual(result.previews?.first?.title, "Source title")
      XCTAssertNotNil(result.previews?.first?.thumbnail)
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testCancelledIntakeNeverCreatesOrClaimsADraft() throws {
      let cancellation = ShareCancellation()
      cancellation.cancel()
      let item = NSExtensionItem()
      item.attachments = [NSItemProvider(object: URL(string: link)! as NSURL)]
      XCTAssertThrowsError(
        try ShareIntake.importItems([item], store: store, cancellation: cancellation)
      ) {
        XCTAssertEqual($0 as? ShareFailure, .cancelled)
      }
      XCTAssertTrue(try store.list().isEmpty)
    }
    func testCancellationInterruptsAProviderBeforeItCanPublishADraft() async throws {
      let cancellation = ShareCancellation()
      let started = expectation(description: "provider read started")
      let provider = NSItemProvider()
      provider.registerDataRepresentation(
        forTypeIdentifier: UTType.url.identifier, visibility: .all
      ) { _ in
        started.fulfill()
        return Progress(totalUnitCount: 1)
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let task = Task.detached {
        try ShareIntake.importItems([item], store: self.store, cancellation: cancellation)
      }
      await fulfillment(of: [started], timeout: 3)
      cancellation.cancel()
      switch await task.result {
      case .success: XCTFail("Cancelled provider must not publish a draft")
      case .failure(let error): XCTAssertEqual(error as? ShareFailure, .cancelled)
      }
      XCTAssertTrue(try store.list().isEmpty)
    }
    func testNonImageDualURLProvidersKeepRemoteLinksAndRejectLocalURLs() async throws {
      for raw in [link, "file:///private/fixture.html"] {
        let provider = NSItemProvider()
        provider.registerItem(forTypeIdentifier: UTType.url.identifier) { complete, _, _ in
          complete?(URL(string: raw)! as NSURL, nil)
        }
        provider.registerItem(forTypeIdentifier: UTType.fileURL.identifier) { complete, _, _ in
          XCTFail("The local-file alternative must not be requested")
          complete?(nil, NSError(domain: "fixture", code: 1))
        }
        let item = NSExtensionItem()
        item.attributedContentText = NSAttributedString(string: "Keep accompanying text")
        item.attachments = [provider]
        let result = try await Task.detached { try ShareIntake.importItems([item], store: self.store) }.value
        XCTAssertTrue(result.files.isEmpty)
        XCTAssertTrue(result.text.contains("Keep accompanying text"))
        if raw == link {
          XCTAssertTrue(result.text.contains(link))
          XCTAssertTrue(result.importFailures.isEmpty)
        } else {
          XCTAssertEqual(result.importFailures, ["unsupported_url"])
        }
      }
    }

    func testDualURLImageProviderStillStagesAPhotoInsteadOfItsFileURL() throws {
      let source = root.appendingPathComponent("source.png")
      try PhotoFixture.write(source)
      let provider = TrackedPhoto(source: source)
      for type in [UTType.url, .fileURL] {
        provider.registerItem(forTypeIdentifier: type.identifier) { complete, _, _ in
          XCTFail("Local images must use their image representation")
          complete?(nil, NSError(domain: "fixture", code: 1))
        }
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try ShareIntake.importItems([item], store: store)
      XCTAssertEqual(result.files.filter { !$0.thumbnail }.count, 1)
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertEqual(provider.loads, 1)
    }

    func testPublicURLAndAccompanyingTextImportOnceWithoutFetching() async throws {
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: "Useful accompanying prose " + link)
      item.attachments = [NSItemProvider(object: URL(string: link)! as NSURL)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, "Useful accompanying prose " + link)
      XCTAssertEqual(result.operation.state, .ready)
      XCTAssertTrue(result.importFailures.isEmpty, result.importFailures.joined(separator: ","))
      XCTAssertNil(result.previews)
    }
    func testSystemStringProvider() async throws {
      let item = NSExtensionItem()
      item.attachments = [NSItemProvider(object: "Substantive text 😀" as NSString)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, "Substantive text 😀")
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testStringOnlyProviderAndAttributedURLImportWithoutDuplicateOrFailure() async throws {
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [StringProvider(object: link as NSString)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertNil(TextShare.validation(result))
    }
    func testStringOnlyProviderPreservesAccompanyingProse() async throws {
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [StringProvider(object: "A substantive note \(link)" as NSString)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, "A substantive note \(link)")
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testStringFallbackStillRejectsOversizedText() async throws {
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [StringProvider(object: String(repeating: "😀", count: 20_000) as NSString)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertEqual(result.importFailures, ["quota"])
    }
    func testOversizedFileCannotFallBackToSmallerStringAlternative() async throws {
      let file = root.appendingPathComponent("oversized.txt")
      try Data(repeating: 65, count: ShareLimits.textBytes + 1).write(to: file)
      let provider = StringProvider(object: link as NSString)
      provider.offeredFile = file
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.importFailures, ["quota"])
    }
    func testInvalidUTF8FileCanUsePublicStringRepresentation() async throws {
      let file = root.appendingPathComponent("invalid.txt")
      try Data([255, 255]).write(to: file)
      let provider = StringProvider(object: link as NSString)
      provider.offeredFile = file
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testConcreteUTF16TextRepresentation() async throws {
      let value = "A substantive note 😀 \(link)"
      let file = root.appendingPathComponent("utf16.txt")
      try XCTUnwrap(value.data(using: .utf16)).write(to: file)
      let provider = NSItemProvider()
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.utf16PlainText.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(file, false, nil)
        return nil
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, value)
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testLegacyURLRegisteredAsPlainTextUsesPublicObjectWithoutDecodingArchive() async throws {
      let url = URL(string: link)! as NSURL
      let provider = NSItemProvider()
      provider.registerItem(forTypeIdentifier: UTType.plainText.identifier) { completion, _, _ in
        completion?(url, nil)
      }
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [provider]
      XCTAssertFalse(provider.hasItemConformingToTypeIdentifier(UTType.url.identifier))
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertTrue(result.importFailures.isEmpty)
    }
    func testLegacyWebURLImportDoesNotFetchSource() async throws {
      let queue = DispatchQueue(label: "share-intake-network-test")
      let ready = expectation(description: "Listener ready")
      let probe = expectation(description: "Listener accepts a control connection")
      let fetched = expectation(description: "Source URL must not be fetched")
      fetched.isInverted = true
      let listener = try NWListener(using: .tcp)
      // Owned by queue, including the transition after the control connection.
      var importing = false
      listener.stateUpdateHandler = { if case .ready = $0 { ready.fulfill() } }
      listener.newConnectionHandler = { connection in
        if importing { fetched.fulfill() } else { probe.fulfill() }
        connection.cancel()
      }
      listener.start(queue: queue)
      defer { listener.cancel() }
      await fulfillment(of: [ready], timeout: 3)
      let port = try XCTUnwrap(listener.port)
      let control = NWConnection(host: "127.0.0.1", port: port, using: .tcp)
      control.start(queue: queue)
      await fulfillment(of: [probe], timeout: 3)
      control.cancel()
      queue.sync { importing = true }
      let url = URL(string: "https://127.0.0.1:\(port.rawValue)/must-not-fetch")! as NSURL
      let provider = NSItemProvider()
      provider.registerItem(forTypeIdentifier: UTType.plainText.identifier) { completion, _, _ in
        completion?(url, nil)
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, url.absoluteString)
      XCTAssertTrue(result.importFailures.isEmpty)
      await fulfillment(of: [fetched], timeout: 0.5)
    }
    func testLegacyFileURLRegisteredAsPlainTextIsNotImported() async throws {
      let provider = NSItemProvider()
      provider.registerItem(forTypeIdentifier: UTType.plainText.identifier) { completion, _, _ in
        completion?(self.root.appendingPathComponent("private.txt") as NSURL, nil)
      }
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: link)
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertFalse(result.importFailures.isEmpty)
    }
    func testPublicTextFileAndTitleMetadata() async throws {
      let url = root.appendingPathComponent("text.txt")
      try Data("A substantive note ".appending(link).utf8).write(to: url)
      let provider = NSItemProvider()
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.plainText.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(url, false, nil)
        return nil
      }
      let item = NSExtensionItem()
      item.attributedTitle = NSAttributedString(string: "Source title")
      item.attachments = [provider, NSItemProvider(object: URL(string: link)! as NSURL)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, "A substantive note " + link)
      XCTAssertEqual(result.previews?.first?.title, "Source title")
      XCTAssertTrue(result.importFailures.isEmpty, result.importFailures.joined(separator: ","))
    }
    func testSupportedPublicMetadataAndImageAreRetainedLocally() async throws {
      let data = png
      let image = root.appendingPathComponent("image.png")
      try data.write(to: image)
      let provider = NSItemProvider(object: URL(string: link)! as NSURL)
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(image, false, nil)
        return nil
      }
      let item = NSExtensionItem()
      item.attributedTitle = NSAttributedString(string: "<b>Supplied as plain text</b>")
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.previews?.first?.title, "<b>Supplied as plain text</b>")
      XCTAssertEqual(result.files.count, 1)
      let file = try XCTUnwrap(result.files.first)
      XCTAssertTrue(file.thumbnail)
      XCTAssertNil(file.operation)
      XCTAssertNil(result.previews?.first?.image_upload_id)
      XCTAssertEqual(
        try store.readFile(
          result.id, file: file.id, owner: result.owner!, offset: 0, count: 1024), data)
    }
    func testSeparatePhotoIsImportedRatherThanInferredAsLinkThumbnail() async throws {
      let image = NSItemProvider()
      let data = png
      image.registerDataRepresentation(forTypeIdentifier: UTType.png.identifier, visibility: .all) {
        completion in
        completion(data, nil)
        return nil
      }
      let item = NSExtensionItem()
      item.attachments = [NSItemProvider(object: URL(string: link)! as NSURL), image]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, link)
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertEqual(result.files.filter { !$0.thumbnail }.count, 1)
      XCTAssertFalse(result.files[0].thumbnail)
      XCTAssertNil(result.previews)
    }
    func testPhotosPreserveOrderAndOneConcreteRepresentationWhileAccessIsValid() async throws {
      let item = NSExtensionItem()
      var providers: [NSItemProvider] = []
      for (name, type) in [("first.heic", UTType.heic), ("second.png", UTType.png)] {
        let url = root.appendingPathComponent(name)
        try PhotoFixture.write(url, type: type)
        let provider = NSItemProvider()
        provider.suggestedName = name
        provider.registerFileRepresentation(
          forTypeIdentifier: type.identifier, fileOptions: [], visibility: .all
        ) { completion in
          completion(url, false, nil)
          // Provider access expires here, before importItems returns.
          try? FileManager.default.removeItem(at: url)
          return nil
        }
        provider.registerDataRepresentation(
          forTypeIdentifier: UTType.jpeg.identifier, visibility: .all
        ) { _ in
          XCTFail("A logical photo must not be imported twice through its alternatives")
          return nil
        }
        providers.append(provider)
      }
      item.attachments = providers
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.files.map(\.name), ["first.heic", "second.png"])
      XCTAssertEqual(result.files.map(\.mime), ["image/heic", "image/png"])
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertEqual(result.text, "")
      for file in result.files {
        try store.withVerifiedFile(result.id, file: file.id, owner: result.owner!) { url, _ in
          XCTAssertEqual(try PhotoShare.mime(url), file.mime)
        }
      }
    }
    func testInterruptedPhotoBatchNeverBecomesASendablePartialSelection() async throws {
      let source = root.appendingPathComponent("photo.png")
      try PhotoFixture.write(source)
      let provider = NSItemProvider()
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(source, false, nil)
        return nil
      }
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: "Keep this caption")
      item.attachments = [provider, provider]
      let cancellation = ShareCancellation()
      do {
        _ = try await Task.detached {
          try ShareIntake.importItems(
            [item], store: self.store, cancellation: cancellation,
            staged: { record in
              if record.files.count == 1 { cancellation.cancel() }
            })
        }.value
        XCTFail("Interrupted import must not complete")
      } catch { XCTAssertEqual(error as? ShareFailure, .cancelled) }
      let saved = try XCTUnwrap(store.list().first)
      XCTAssertEqual(saved.files.count, 1)
      XCTAssertEqual(saved.text, "Keep this caption")
      XCTAssertTrue(saved.importFailures.contains("incomplete_import"))
    }
    func testSystemUIImageProviderImportsAPhotoWithoutText() async throws {
      let image = UIGraphicsImageRenderer(size: CGSize(width: 32, height: 24)).image { context in
        UIColor.systemBlue.setFill()
        context.fill(CGRect(x: 0, y: 0, width: 32, height: 24))
      }
      let item = NSExtensionItem()
      item.attachments = [NSItemProvider(object: image)]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.files.filter { !$0.thumbnail }.count, 1)
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertNil(TextShare.validation(result))
    }
    func testTooManyPhotosAndUnreadablePhotoCannotSendAPartialImport() async throws {
      let provider = NSItemProvider()
      let url = root.appendingPathComponent("photo.png")
      try PhotoFixture.write(url)
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(url, false, nil)
        return nil
      }
      let broken = NSItemProvider()
      broken.registerFileRepresentation(
        forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(nil, false, NSError(domain: "synthetic", code: 1))
        return nil
      }
      for providers in [Array(repeating: provider, count: 11), [provider, broken]] {
        let item = NSExtensionItem()
        item.attachments = providers
        let result = try await Task.detached {
          try ShareIntake.importItems([item], store: self.store)
        }.value
        XCTAssertFalse(result.importFailures.isEmpty)
        XCTAssertFalse(result.importFailures.contains("incomplete_import"))
        XCTAssertLessThanOrEqual(result.files.count, 10)
      }
    }
    func testOversizedOptionalSourceTitleNeverBlocksTextSending() async throws {
      for metadataTitle in [false, true] {
        let item = NSExtensionItem()
        let title = String(repeating: "🧪", count: 301)
        if metadataTitle {
          let metadata = LPLinkMetadata()
          metadata.originalURL = URL(string: link)
          metadata.title = title
          let provider = NSItemProvider()
          provider.registerItem(forTypeIdentifier: UTType.url.identifier) { completion, _, _ in
            completion?(metadata, nil)
          }
          item.attachments = [provider]
        } else {
          item.attributedTitle = NSAttributedString(string: title)
          item.attachments = [NSItemProvider(object: URL(string: link)! as NSURL)]
        }
        let result = try await Task.detached {
          try ShareIntake.importItems([item], store: self.store)
        }.value
        XCTAssertEqual(result.text, link)
        XCTAssertTrue(result.importFailures.isEmpty)
        XCTAssertNil(TextShare.validation(result))
      }
    }
    func testUnsupportedURLRepresentationsKeepAccompanyingText() async throws {
      for raw in ["mailto:test@example.org", "file:///private/fixture.txt", "custom:fixture"] {
        let metadata = LPLinkMetadata()
        metadata.originalURL = URL(string: raw)
        for value: NSSecureCoding in [
          URL(string: raw)! as NSURL, raw as NSString, Data(raw.utf8) as NSData, metadata,
        ] {
          let item = NSExtensionItem()
          item.attributedContentText = NSAttributedString(string: "Keep this text")
          let provider = NSItemProvider()
          provider.registerItem(forTypeIdentifier: UTType.url.identifier) { completion, _, _ in
            completion?(value, nil)
          }
          item.attachments = [provider]
          let result = try await Task.detached {
            try ShareIntake.importItems([item], store: self.store)
          }.value
          XCTAssertEqual(result.text, "Keep this text")
          XCTAssertEqual(result.importFailures, ["unsupported_url"])
        }
      }
    }
    func testMatrixLinkKeepsTheURLAndStagesNoCard() async throws {
      let matrix = "https://matrix.to/#/!room:example.org/$event"
      let metadata = LPLinkMetadata()
      metadata.originalURL = URL(string: matrix)
      metadata.title = "matrix.to"
      let provider = NSItemProvider()
      provider.registerItem(forTypeIdentifier: UTType.url.identifier) { completion, _, _ in
        completion?(metadata, nil)
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, matrix)
      XCTAssertNil(result.previews)
      XCTAssertTrue(result.importFailures.isEmpty)
      XCTAssertNil(TextShare.validation(result))
    }

    func testUnrecognizedImageFallsBackToTextCard() async throws {
      let image = root.appendingPathComponent("image.png")
      try Data("Not an image".utf8).write(to: image)
      let metadata = LPLinkMetadata()
      metadata.originalURL = URL(string: link)
      metadata.title = "Text survives"
      let suppliedImage = NSItemProvider()
      suppliedImage.registerFileRepresentation(
        forTypeIdentifier: UTType.png.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(image, false, nil)
        return nil
      }
      metadata.imageProvider = suppliedImage
      let provider = NSItemProvider()
      provider.registerItem(forTypeIdentifier: UTType.url.identifier) { completion, _, _ in
        completion?(metadata, nil)
      }
      let item = NSExtensionItem()
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.previews?.first?.title, "Text survives")
      XCTAssertTrue(result.files.isEmpty)
      XCTAssertNil(TextShare.validation(result))
    }
    func testProviderFailureRetainsOtherContentAndPreventsSilentPartialSend() async throws {
      let provider = NSItemProvider()
      provider.registerFileRepresentation(
        forTypeIdentifier: UTType.plainText.identifier, fileOptions: [], visibility: .all
      ) { completion in
        completion(nil, false, NSError(domain: "synthetic", code: 1))
        return nil
      }
      let item = NSExtensionItem()
      item.attributedContentText = NSAttributedString(string: "Retained text")
      item.attachments = [provider]
      let result = try await Task.detached {
        try ShareIntake.importItems([item], store: self.store)
      }.value
      XCTAssertEqual(result.text, "Retained text")
      XCTAssertEqual(result.importFailures, ["unavailable"])
      XCTAssertEqual(result.operation.state, .ready)
    }
  }
#endif
