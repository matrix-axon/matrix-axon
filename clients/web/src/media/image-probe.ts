import {
  abortable,
  dimension,
  encodeThumbnail,
  fitWithin,
  hasTransparency,
  type MediaProbe,
  PROBE_TIMEOUT_MS,
} from './media-probe'

/**
 * Send-time thumbnails for images axon-server cannot decode (ADR 0142 § 3
 * and § 7, issue 1209).
 *
 * The server thumbnails PNG, JPEG, GIF and WebP itself (`image_send.rs`), for
 * every client. HEIC, HEIF and AVIF it cannot read: the only practical HEIC
 * decoder is LGPL (ADR 0101). Safari decodes both natively, so when the
 * browser can decode the image, the web client draws it into § 2's box,
 * reports its dimensions, and stages the thumbnail with the send. That gives
 * Chromium and Gecko recipients something to show for an iPhone photo, since
 * they decode no HEIC at all.
 *
 * Best-effort, like the video probe: a format this browser cannot decode
 * either, or a decode past the 10 s budget, sends the image as before.
 */

/**
 * The declared types the server decodes itself, by their bare
 * `type/subtype`. An image of any other `image/*` type gets a client
 * thumbnail when the browser can make one. `image/apng` is a PNG to the
 * server's sniffer, and `image/jpg` and `image/pjpeg` are JPEG aliases
 * browsers and phones still declare.
 */
const SERVER_DECODED = new Set([
  'image/png',
  'image/apng',
  'image/jpeg',
  'image/jpg',
  'image/pjpeg',
  'image/gif',
  'image/webp',
])

function bareType(type: string): string {
  return type.split(';', 1)[0]!.trim().toLowerCase()
}

/**
 * Whether `file` is an image the server cannot thumbnail, so the client
 * should try. The server sniffs the bytes rather than trusting the type, but
 * the type is all a client can cheaply go on, and a wrong guess costs only a
 * thumbnail the server would have made anyway: a supplied one wins (§ 4).
 */
export function needsClientThumbnail(file: Blob): boolean {
  const type = bareType(file.type)
  return type.startsWith('image/') && !SERVER_DECODED.has(type)
}

/** Seams for tests: jsdom decodes no images and has no canvas. */
export interface ImageProbeDeps {
  decode?: (file: Blob) => Promise<ImageBitmap>
  createCanvas?: () => HTMLCanvasElement
  timeoutMs?: number
}

/**
 * Decode upright: `from-image` applies the EXIF (or HEIF `irot`)
 * orientation, so the dimensions and the thumbnail are both as displayed.
 */
function decodeUpright(file: Blob): Promise<ImageBitmap> {
  return createImageBitmap(file, { imageOrientation: 'from-image' })
}

/**
 * An image's upright dimensions and a thumbnail inside § 2's box, or `null`
 * when the browser could not decode it in time. A decoded image whose
 * thumbnail will not encode keeps its dimensions and gets no thumbnail.
 *
 * The whole image is decoded once, as the composer's preview already does
 * (`downscale-preview.ts`), and the bitmap is released on every path.
 */
export async function probeImage(
  file: Blob,
  deps: ImageProbeDeps = {},
): Promise<MediaProbe | null> {
  if (deps.decode === undefined && typeof createImageBitmap !== 'function')
    return null
  const decode = deps.decode ?? decodeUpright
  const controller = new AbortController()
  const { signal } = controller
  const timer = setTimeout(
    () => controller.abort(),
    deps.timeoutMs ?? PROBE_TIMEOUT_MS,
  )
  try {
    const decoding = decode(file)
    // A decode that finishes after the budget ran out has nobody to close
    // its bitmap, so it closes itself.
    decoding.then(
      (bitmap) => {
        if (signal.aborted) bitmap.close()
      },
      () => {},
    )
    const bitmap = await abortable(decoding, signal)
    try {
      const { width, height } = bitmap
      if (!dimension(width) || !dimension(height)) return null
      const size = fitWithin(width, height)
      const canvas = (
        deps.createCanvas ?? (() => document.createElement('canvas'))
      )()
      canvas.width = size.width
      canvas.height = size.height
      const context = canvas.getContext('2d')
      let poster: Blob | null = null
      if (context !== null) {
        context.drawImage(bitmap, 0, 0, size.width, size.height)
        let alpha = false
        try {
          alpha = hasTransparency(
            context.getImageData(0, 0, size.width, size.height).data,
          )
        } catch {
          // A canvas that will not read back is treated as opaque.
        }
        poster = await encodeThumbnail(canvas, signal, alpha)
      }
      return { info: { width, height }, poster }
    } finally {
      bitmap.close()
    }
  } catch {
    return null
  } finally {
    clearTimeout(timer)
    controller.abort()
  }
}
