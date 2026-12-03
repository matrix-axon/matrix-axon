import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { describe, expect, it, vi } from 'vitest'
import { POSTER_JPEG_QUALITY } from './media-probe'
import {
  isPdf,
  isPlainPaper,
  MAX_PDF_IMAGE_PIXELS,
  MAX_PDF_PROBE_BYTES,
  pageScale,
  probePdf,
  type PdfProbeDeps,
} from './pdf-probe'

/**
 * The PDF first-page probe (ADR 0142 § 7, issue 1209), against real pdf.js
 * and fixture documents: a 200 × 100 pt page with one blue rectangle, the
 * same page behind a user password and behind only an owner password (all
 * three made with `mutool`), and the same page filled by a black greyscale
 * image of 64 × 64 or of 5000 × 5000 pixels (written by hand: 25 KB of Flate
 * for 25 MP). jsdom has no canvas, so the page renders into a stub context
 * that accepts every call.
 */

const FIXTURES = resolve('src/media/fixtures')
const fixture = (name: string) =>
  new Blob([readFileSync(resolve(FIXTURES, name))], {
    type: 'application/pdf',
  })

/** pdf.js's Node build, with its worker run in-process. */
async function nodePdfjs() {
  const pdfjs = await import('pdfjs-dist/legacy/build/pdf.mjs')
  pdfjs.GlobalWorkerOptions.workerSrc = pathToFileURL(
    resolve('node_modules/pdfjs-dist/legacy/build/pdf.worker.mjs'),
  ).href
  return pdfjs
}

/** Calls that put a mark on the page, after its background. */
const MARKS = new Set(['fill', 'stroke', 'drawImage', 'fillText', 'fillRect'])

/**
 * A 2D context that records every call and ignores it. Reading it back gives
 * plain paper until something marks the page, and grey after: a raster this
 * stub does not keep, reduced to the one fact the probe checks.
 */
function stubContext(canvas: StubCanvas): CanvasRenderingContext2D {
  return new Proxy(
    {},
    {
      get(_target, property) {
        if (property === 'canvas') return canvas
        if (property === 'getTransform') return () => new DOMMatrix()
        if (property === 'getImageData')
          return (_x: number, _y: number, w: number, h: number) => {
            const marked = canvas.calls
              .slice(1)
              .some(([name]) => MARKS.has(name as string))
            return {
              data: new Uint8ClampedArray(w * h * 4).fill(marked ? 128 : 255),
            }
          }
        if (typeof property !== 'string') return undefined
        return (...args: unknown[]) => {
          canvas.calls.push([property, ...args])
          return undefined
        }
      },
      set: () => true,
    },
  ) as CanvasRenderingContext2D
}

class StubCanvas {
  width = 0
  height = 0
  calls: unknown[][] = []
  encoded: { type?: string; quality?: unknown } | null = null
  private readonly result: Blob | null
  constructor(
    result: Blob | null = new Blob(['jpeg'], { type: 'image/jpeg' }),
  ) {
    this.result = result
  }
  getContext() {
    return stubContext(this)
  }
  toBlob(
    callback: (blob: Blob | null) => void,
    type?: string,
    quality?: unknown,
  ) {
    this.encoded = { type, quality }
    queueMicrotask(() => callback(this.result))
  }
}

function deps(canvas = new StubCanvas()): PdfProbeDeps & {
  canvas: StubCanvas
} {
  return {
    canvas,
    loadPdfjs: nodePdfjs,
    createCanvas: () => canvas as unknown as HTMLCanvasElement,
  }
}

describe('isPdf', () => {
  it('takes a declared PDF, or an untyped file named .pdf', () => {
    expect(isPdf(new File([], 'a.bin', { type: 'application/pdf' }))).toBe(true)
    expect(isPdf(new File([], 'Report.PDF'))).toBe(true)
    expect(
      isPdf(new File([], 'report.pdf', { type: 'application/octet-stream' })),
    ).toBe(true)
  })

  it('leaves other files, whatever their name', () => {
    expect(isPdf(new File([], 'notes.txt', { type: 'text/plain' }))).toBe(false)
    // A declared type other than the generic ones is believed over the name.
    expect(isPdf(new File([], 'page.pdf', { type: 'text/html' }))).toBe(false)
    expect(isPdf(new File([], 'pdf'))).toBe(false)
  })
})

describe('isPlainPaper', () => {
  it('finds any mark on the page, however small', () => {
    const page = new Uint8ClampedArray(4 * 800 * 600).fill(255)
    expect(isPlainPaper(page)).toBe(true)
    // One grey text pixel in half a million; a sample would miss it.
    page.set([180, 180, 180], 4 * 123_457)
    expect(isPlainPaper(page)).toBe(false)
  })

  it('counts near-white as paper', () => {
    expect(isPlainPaper(new Uint8ClampedArray([250, 252, 255, 255]))).toBe(true)
  })
})

describe('pageScale', () => {
  it('fits a page inside 800 × 600, drawing a small page larger', () => {
    // US Letter, 612 × 792 pt: portrait, so the height binds.
    expect(pageScale(612, 792) * 792).toBeCloseTo(600)
    expect(pageScale(200, 100)).toBe(4)
    expect(pageScale(4000, 1000)).toBe(0.2)
  })
})

describe('probePdf', () => {
  it('renders page 1 into the box as a JPEG, with no info', async () => {
    const d = deps()
    const probe = await probePdf(fixture('page.pdf'), d)

    expect(probe).toEqual({ info: null, poster: expect.any(Blob) })
    // 200 × 100 pt at a scale of 4.
    expect([d.canvas.width, d.canvas.height]).toEqual([800, 400])
    // Paper first, then the page's rectangle at the fitted scale.
    expect(d.canvas.calls[0]).toEqual(['fillRect', 0, 0, 800, 400])
    expect(d.canvas.calls).toContainEqual(['transform', 4, 0, 0, -4, 0, 400])
    expect(d.canvas.calls.some(([name]) => name === 'fill')).toBe(true)
    expect(d.canvas.encoded).toEqual({
      type: 'image/jpeg',
      quality: POSTER_JPEG_QUALITY,
    })
  })

  it('draws an image under the pixel cap', async () => {
    const d = deps()
    const probe = await probePdf(fixture('small-image.pdf'), d)

    expect(probe?.poster).toBeInstanceOf(Blob)
    expect(d.canvas.calls.some(([name]) => name === 'drawImage')).toBe(true)
  })

  it('never decodes an image over the pixel cap, and sends no paper', async () => {
    // 5000 × 5000 is 25 MP in a 25 KB file. pdf.js leaves it out rather than
    // allocate it (uncapped it takes seconds and a 25 MB raster in Node, and
    // can kill a phone's tab), so the page is plain paper and no thumbnail
    // goes out; the PDF itself still sends.
    expect(5000 * 5000).toBeGreaterThan(MAX_PDF_IMAGE_PIXELS)
    const d = deps()
    const probe = await probePdf(fixture('huge-image.pdf'), d)

    expect(probe).toBeNull()
    expect(d.canvas.calls.some(([name]) => name === 'drawImage')).toBe(false)
    expect(d.canvas.encoded).toBeNull()
  })

  it('sends no thumbnail for a PDF that needs a password', async () => {
    const d = deps()
    expect(await probePdf(fixture('password.pdf'), d)).toBeNull()
    expect(d.canvas.encoded).toBeNull()
  })

  it('renders a PDF encrypted only with an owner password', async () => {
    // It opens for anyone, so its first page is no secret.
    const probe = await probePdf(fixture('owner-password.pdf'), deps())
    expect(probe?.poster).toBeInstanceOf(Blob)
  })

  it('sends no thumbnail for bytes pdf.js cannot parse', async () => {
    const d = deps()
    const garbage = new Blob(['<html>not a pdf</html>'], {
      type: 'application/pdf',
    })
    expect(await probePdf(garbage, d)).toBeNull()
    expect(d.canvas.encoded).toBeNull()
  })

  it('loads nothing for an empty PDF or one over the size cap', async () => {
    const loadPdfjs = vi.fn(nodePdfjs)
    const huge = {
      size: MAX_PDF_PROBE_BYTES + 1,
      arrayBuffer: () => Promise.reject(new Error('read')),
    } as unknown as Blob
    expect(await probePdf(huge, { ...deps(), loadPdfjs })).toBeNull()
    expect(await probePdf(new Blob([]), { ...deps(), loadPdfjs })).toBeNull()
    expect(loadPdfjs).not.toHaveBeenCalled()
  })

  it('sends no thumbnail when the page will not encode', async () => {
    const probe = await probePdf(
      fixture('page.pdf'),
      deps(new StubCanvas(null)),
    )
    expect(probe).toBeNull()
  })

  it('gives up when pdf.js does not load in time', async () => {
    const probe = await probePdf(fixture('page.pdf'), {
      ...deps(),
      loadPdfjs: () => new Promise(() => {}),
      timeoutMs: 20,
    })
    expect(probe).toBeNull()
  })

  it('gives up on a render past the budget, and destroys the document', async () => {
    const destroy = vi.fn(() => Promise.resolve())
    const page = {
      getViewport: ({ scale }: { scale: number }) => ({
        width: 612 * scale,
        height: 792 * scale,
      }),
      render: () => ({ promise: new Promise(() => {}) }),
    }
    const loadPdfjs = () =>
      Promise.resolve({
        getDocument: () => ({
          promise: Promise.resolve({ getPage: () => Promise.resolve(page) }),
          destroy,
        }),
      } as unknown as Awaited<
        ReturnType<NonNullable<PdfProbeDeps['loadPdfjs']>>
      >)
    const d = deps()

    const probe = await probePdf(fixture('page.pdf'), {
      ...d,
      loadPdfjs,
      timeoutMs: 20,
    })

    expect(probe).toBeNull()
    expect(destroy).toHaveBeenCalledTimes(1)
    expect(d.canvas.encoded).toBeNull()
  })

  it('refuses a page with no size', async () => {
    const page = {
      getViewport: () => ({ width: 0, height: 792 }),
      render: vi.fn(),
    }
    const loadPdfjs = () =>
      Promise.resolve({
        getDocument: () => ({
          promise: Promise.resolve({ getPage: () => Promise.resolve(page) }),
          destroy: () => Promise.resolve(),
        }),
      } as unknown as Awaited<
        ReturnType<NonNullable<PdfProbeDeps['loadPdfjs']>>
      >)

    expect(
      await probePdf(fixture('page.pdf'), { ...deps(), loadPdfjs }),
    ).toBeNull()
    expect(page.render).not.toHaveBeenCalled()
  })
})
