import type * as PdfjsLib from 'pdfjs-dist'
import {
  abortable,
  encodeThumbnail,
  type MediaProbe,
  POSTER_MAX_HEIGHT,
  POSTER_MAX_WIDTH,
  PROBE_TIMEOUT_MS,
} from './media-probe'
import { loadPdfjs } from './pdfjs'

/**
 * A PDF's first page as a send-time thumbnail (ADR 0142 § 7, issue 1209).
 *
 * The server has no PDF renderer, and the web client already lazy-loads
 * pdf.js for its viewer, so the sender renders page 1 into § 2's box and
 * stages it with the send, as it does a video's poster. A PDF goes out as
 * `m.file`, which carries a thumbnail but no `info` dimensions, so the probe
 * reports only the thumbnail.
 *
 * Few other clients show a thumbnail on `m.file`; Axon's PDF tile does
 * (`MediaTile.tsx`).
 *
 * Best-effort: a PDF that needs a password, one pdf.js cannot parse, one over
 * [`MAX_PDF_PROBE_BYTES`], a first page that draws as plain paper, or a
 * render past the 10 s budget sends without a thumbnail.
 */

/**
 * The largest PDF rendered for a thumbnail. pdf.js parses from a copy of
 * the whole file, so this is a memory bound on top of the upload itself;
 * a larger document is sent without one.
 */
export const MAX_PDF_PROBE_BYTES = 50 * 1024 * 1024

/**
 * The most pixels pdf.js decodes for any one image on the page
 * (`maxImageSize`), so a small file cannot expand into a huge raster.
 *
 * The file-size cap bounds nothing here: a few KiB of Flate can declare a
 * 100-megapixel image, and pdf.js allocates the whole decoded raster in its
 * worker, then again on a canvas, before anything is scaled down. The 10 s
 * budget cannot stop that either, since a decode in the worker runs to the
 * end. An image over the cap is left out of the page instead (pdf.js's
 * default `ignoreErrors`).
 *
 * 16 MP still admits a whole-page scan at 400 dpi (A4 is about 15.5 MP), the
 * usual shape of a scanned document, at 64 MiB as RGBA. A scan above it is
 * left out, the page draws as plain paper, and [`isPlainPaper`] drops it.
 */
export const MAX_PDF_IMAGE_PIXELS = 16 * 1024 * 1024

/**
 * The lowest channel value that still counts as paper. A page with any mark
 * on it, even one line of grey text, has pixels below it.
 */
const PAPER_LEVEL = 250

function bareType(type: string): string {
  return type.split(';', 1)[0]!.trim().toLowerCase()
}

/**
 * Whether `file` is a PDF: declared as one, or untyped with a `.pdf` name,
 * as some platforms' pickers leave it.
 */
export function isPdf(file: File): boolean {
  const type = bareType(file.type)
  if (type === 'application/pdf') return true
  return (
    (type === '' || type === 'application/octet-stream') &&
    /\.pdf$/i.test(file.name)
  )
}

/** Seams for tests: jsdom has no canvas, and pdf.js needs a worker. */
export interface PdfProbeDeps {
  loadPdfjs?: () => Promise<Pick<typeof PdfjsLib, 'getDocument'>>
  createCanvas?: () => HTMLCanvasElement
  timeoutMs?: number
}

/**
 * The scale that fits a page of `width` × `height` points inside § 2's box.
 *
 * Unlike a raster source, a page has no pixel size to stay under, so a page
 * smaller than the box is drawn larger: § 2's "never upscale" is about not
 * inventing pixels, and a vector page has them to give.
 */
export function pageScale(width: number, height: number): number {
  return Math.min(POSTER_MAX_WIDTH / width, POSTER_MAX_HEIGHT / height)
}

/**
 * Whether RGBA pixels are all near-white: a page with nothing drawn on it, or
 * whose only content was an image over [`MAX_PDF_IMAGE_PIXELS`]. Such a
 * thumbnail says less than the tile's placeholder, so none is sent.
 *
 * Every pixel is checked, not a sample as `isBlankFrame` does for a video
 * frame: a page of sparse text is mostly paper, and a sample can miss it.
 * An 800 × 600 page is under half a million pixels.
 */
export function isPlainPaper(data: ArrayLike<number>): boolean {
  for (let i = 0; i < data.length; i += 4) {
    if (
      data[i]! < PAPER_LEVEL ||
      data[i + 1]! < PAPER_LEVEL ||
      data[i + 2]! < PAPER_LEVEL
    )
      return false
  }
  return true
}

/**
 * Page 1 of a PDF as a JPEG inside 800 × 600, or `null` when there is none
 * to send. pdf.js runs in its worker, and its document is destroyed on every
 * path, which also stops a render the budget cut short.
 */
export async function probePdf(
  file: Blob,
  deps: PdfProbeDeps = {},
): Promise<MediaProbe | null> {
  if (file.size === 0 || file.size > MAX_PDF_PROBE_BYTES) return null
  const controller = new AbortController()
  const { signal } = controller
  const timer = setTimeout(
    () => controller.abort(),
    deps.timeoutMs ?? PROBE_TIMEOUT_MS,
  )
  let loading: { destroy: () => Promise<void> } | null = null
  try {
    const pdfjs = await abortable((deps.loadPdfjs ?? loadPdfjs)(), signal)
    const data = new Uint8Array(await abortable(file.arrayBuffer(), signal))
    // No `password`: a document that needs one rejects with a
    // `PasswordException`, and is sent without a thumbnail. One that is
    // encrypted only to restrict printing or copying opens for anyone, so
    // its first page is no secret from the room it is sent to.
    const task = pdfjs.getDocument({
      data,
      enableXfa: false,
      maxImageSize: MAX_PDF_IMAGE_PIXELS,
    })
    loading = task
    const document = await abortable(task.promise, signal)
    const page = await abortable(document.getPage(1), signal)
    const unscaled = page.getViewport({ scale: 1 })
    if (
      !(Number.isFinite(unscaled.width) && unscaled.width > 0) ||
      !(Number.isFinite(unscaled.height) && unscaled.height > 0)
    )
      return null
    const viewport = page.getViewport({
      scale: pageScale(unscaled.width, unscaled.height),
    })
    const canvas = (
      deps.createCanvas ?? (() => window.document.createElement('canvas'))
    )()
    canvas.width = Math.max(1, Math.floor(viewport.width))
    canvas.height = Math.max(1, Math.floor(viewport.height))
    // Paper, not transparency: a page with no background of its own would
    // otherwise encode black.
    await abortable(
      page.render({ canvas, viewport, background: 'white' }).promise,
      signal,
    )
    let plain = false
    try {
      plain = isPlainPaper(
        canvas.getContext('2d')!.getImageData(0, 0, canvas.width, canvas.height)
          .data,
      )
    } catch {
      // A canvas that will not read back cannot be checked, and is sent.
    }
    if (plain) return null
    const poster = await encodeThumbnail(canvas, signal)
    return poster === null ? null : { info: null, poster }
  } catch {
    return null
  } finally {
    clearTimeout(timer)
    controller.abort()
    // Destroying the loading task cancels a render still running and frees
    // the worker, whichever path got here.
    void loading?.destroy().catch(() => {})
  }
}
