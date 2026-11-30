import LinkPresentation
import SwiftUI
import UIKit
import UniformTypeIdentifiers

@testable import AxonIncomingShare

/// Simulator-only sender; no Keychain, App Group, server, or account access.
@main
final class SourceApp: UIResponder, UIApplicationDelegate {
  func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions options: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    // This disposable host tests settled UI state. On CI, XCTest repeatedly
    // waited 60 seconds for a missing animation-complete notification after
    // dismissing the caption keyboard, although later queries and typing worked.
    UIView.setAnimationsEnabled(false)
    return true
  }
}

/// The host's only scene. iOS 27 stops an app that does not adopt the scene
/// lifecycle at launch (a SIGTRAP in UIKit's no-scene-lifecycle check), so the
/// window is made here, and the manifest naming this class is declared by the
/// ShareSource target in test-sharing-simulator.mjs.
final class SourceSceneDelegate: UIResponder, UIWindowSceneDelegate {
  var window: UIWindow?
  func scene(
    _ scene: UIScene, willConnectTo session: UISceneSession,
    options connectionOptions: UIScene.ConnectionOptions
  ) {
    guard let windowScene = scene as? UIWindowScene else { return }
    let window = UIWindow(windowScene: windowScene)
    window.rootViewController = SourceController()
    window.makeKeyAndVisible()
    self.window = window
  }
}

private final class DecoratedURL: NSObject, UIActivityItemSource {
  let url = URL(string: "https://example.org/")!
  func activityViewControllerPlaceholderItem(_ controller: UIActivityViewController) -> Any { url }
  func activityViewController(
    _ controller: UIActivityViewController,
    itemForActivityType type: UIActivity.ActivityType?
  ) -> Any? { url }
  func activityViewControllerLinkMetadata(_ controller: UIActivityViewController) -> LPLinkMetadata?
  {
    let metadata = LPLinkMetadata()
    metadata.url = url
    metadata.originalURL = url
    metadata.title = "Sender decoration is not proof of delivered metadata"
    metadata.imageProvider = NSItemProvider(object: SourceController.image())
    return metadata
  }
}

private final class PassThroughSource: NSObject, UIActivityItemSource {
  let item: Any
  init(_ item: Any) { self.item = item }
  func activityViewControllerPlaceholderItem(_ controller: UIActivityViewController) -> Any { item }
  func activityViewController(
    _ controller: UIActivityViewController,
    itemForActivityType type: UIActivity.ActivityType?
  ) -> Any? { item }
}

private final class SourceController: UIViewController {
  static func image(size: CGSize = CGSize(width: 16, height: 16)) -> UIImage {
    // The fixture dimensions are pixels, independent of simulator display scale.
    let format = UIGraphicsImageRendererFormat()
    format.scale = 1
    format.opaque = true
    return UIGraphicsImageRenderer(size: size, format: format).image { context in
      UIColor.systemBlue.setFill()
      context.fill(CGRect(origin: .zero, size: size))
    }
  }
  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = .systemBackground
    let stack = UIStackView()
    stack.axis = .vertical
    stack.spacing = 20
    stack.translatesAutoresizingMaskIntoConstraints = false
    for (name, selector) in [
      ("source-text", #selector(text)), ("source-url", #selector(url)),
      ("source-decoration", #selector(decoration)), ("source-image", #selector(imageOnly)),
      ("source-image-alternative", #selector(imageAlternative)),
      ("source-multiple-images", #selector(multipleImages)),
      ("source-file", #selector(file)), ("source-video", #selector(video)),
      ("source-photo-size", #selector(photoSize)),
      ("source-photo-size-single", #selector(singlePhotoSize)),
      ("source-photo-message", #selector(photoMessage)),
      ("source-pocket-casts", #selector(pocketCasts)),
      ("source-photo-link", #selector(photoLink)),
    ] {
      let button = UIButton(type: .system)
      button.setTitle(name, for: .normal)
      button.accessibilityIdentifier = name
      button.addTarget(self, action: selector, for: .touchUpInside)
      stack.addArrangedSubview(button)
    }
    view.addSubview(stack)
    NSLayoutConstraint.activate([
      stack.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 20),
      stack.trailingAnchor.constraint(
        equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -20),
      stack.centerYAnchor.constraint(equalTo: view.centerYAnchor),
    ])
  }
  private func show(_ controller: UIActivityViewController) {
    controller.popoverPresentationController?.sourceView = view
    controller.popoverPresentationController?.sourceRect = CGRect(x: 1, y: 1, width: 1, height: 1)
    present(controller, animated: true)
  }
  @objc private func text() {
    show(
      UIActivityViewController(
        activityItems: ["Synthetic text https://example.org/"], applicationActivities: nil))
  }
  @objc private func url() {
    show(
      UIActivityViewController(
        activityItems: [URL(string: "https://example.org/")!], applicationActivities: nil))
  }
  @objc private func decoration() {
    show(UIActivityViewController(activityItems: [DecoratedURL()], applicationActivities: nil))
  }
  @objc private func imageOnly() {
    show(UIActivityViewController(activityItems: [Self.image()], applicationActivities: nil))
  }
  @objc private func photoMessage() { showPhotoComposer(count: 2, message: "Source message https://example.org") }
  @objc private func photoLink() { showPhotoComposer(count: 1, message: "https://example.org") }
  @objc private func photoSize() { showPhotoComposer(count: 2) }
  @objc private func singlePhotoSize() { showPhotoComposer(count: 1) }
  private func showPhotoComposer(count: Int, message: String = "") {
    do {
      let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
      let store = try ShareStore(root: root)
      let session = ShareSession(
        installation: "fixture", server: "https://photo-size-fixture.invalid",
        credentialAvailable: true, expiresAt: nil)
      try store.publish(session, credential: {})
      let config = URLSessionConfiguration.ephemeral
      config.protocolClasses = [PhotoSizeFixtureProtocol.self]
      let model = ShareComposer(
        transport: ShareHTTP(configuration: config),
        prepare: {
          .init(store: store, credential: { (session, "synthetic-token") })
        },
        close: { [weak self] in
          self?.dismiss(animated: true)
          try? FileManager.default.removeItem(at: root)
        })
      let image = Self.image(size: CGSize(width: 2400, height: 1600))
      let item = NSExtensionItem()
      if !message.isEmpty { item.attributedContentText = NSAttributedString(string: message) }
      item.attachments = (0..<count).map { _ in NSItemProvider(object: image) }
      let host = UIHostingController(rootView: ShareComposeView(model: model))
      host.isModalInPresentation = true
      present(host, animated: true)
      model.start([item])
    } catch { assertionFailure("Could not prepare isolated photo fixture") }
  }
  @objc private func multipleImages() {
    show(
      UIActivityViewController(
        activityItems: [Self.image(), Self.image()], applicationActivities: nil))
  }
  private func unsupported(_ type: UTType) {
    let provider = NSItemProvider()
    provider.registerDataRepresentation(forTypeIdentifier: type.identifier, visibility: .all) {
      completion in
      completion(Data("synthetic unsupported file".utf8), nil)
      return nil
    }
    show(
      UIActivityViewController(
        activityItemsConfiguration: UIActivityItemsConfiguration(itemProviders: [provider])))
  }
  @objc private func file() { unsupported(.pdf) }
  @objc private func video() { unsupported(.mpeg4Movie) }
  /// Pocket Casts' episode share (SharingModal.shareData): an NSURL and a
  /// SwiftUI-rendered UIImage, each behind a pass-through UIActivityItemSource.
  @objc private func pocketCasts() {
    guard #available(iOS 16, *) else { return }
    let card = ZStack {
      LinearGradient(colors: [.purple, .black], startPoint: .top, endPoint: .bottom)
      Text("Episode title").font(.title).foregroundColor(.white)
    }.frame(width: 370, height: 618)
    let renderer = ImageRenderer(content: card)
    renderer.scale = 3
    let image = renderer.uiImage ?? UIImage()
    show(
      UIActivityViewController(
        activityItems: [
          PassThroughSource(URL(string: "https://pca.st/episode/00000000-0000-0000-0000-000000000000")! as NSURL),
          PassThroughSource(image),
        ], applicationActivities: nil))
  }
  @objc private func imageAlternative() {
    // The image is an alternative on the URL provider, not a second photo.
    let provider = NSItemProvider(object: URL(string: "https://example.org/")! as NSURL)
    let png = Self.image().pngData()!
    provider.registerDataRepresentation(forTypeIdentifier: UTType.png.identifier, visibility: .all)
    {
      completion in
      completion(png, nil)
      return nil
    }
    show(
      UIActivityViewController(
        activityItemsConfiguration: UIActivityItemsConfiguration(itemProviders: [provider])))
  }
}

/// No shared credentials, real server, or outbound requests in the photo UI fixture.
private final class PhotoSizeFixtureProtocol: URLProtocol {
  override class func canInit(with request: URLRequest) -> Bool {
    request.url?.host == "photo-size-fixture.invalid"
  }
  override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
  override func startLoading() {
    client?.urlProtocol(
      self,
      didReceive: HTTPURLResponse(
        url: request.url!, statusCode: 200,
        httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!,
      cacheStoragePolicy: .notAllowed)
    client?.urlProtocol(self, didLoad: Data("{\"data\":[]}".utf8))
    client?.urlProtocolDidFinishLoading(self)
  }
  override func stopLoading() {}
}
