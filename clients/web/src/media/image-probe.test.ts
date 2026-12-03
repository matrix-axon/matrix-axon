import { describe, expect, it, vi } from 'vitest'
import { needsClientThumbnail, probeImage } from './image-probe'
import { POSTER_JPEG_QUALITY } from './media-probe'

/**
 * The HEIC/AVIF probe (ADR 0142 § 7, issue 1209). jsdom decodes no images
 * and has no canvas, so the bitmap and the canvas are stubs.
 */

function bitmap(width = 4032, height = 3024) {
  return { width, height, close: vi.fn() } as unknown as ImageBitmap & {
    close: ReturnType<typeof vi.fn>
  }
}

class StubCanvas {
  width = 0
  height = 0
  drawn: unknown[][] = []
  encoded: { type?: string; quality?: unknown } | null = null
  private readonly alpha: number
  private readonly result: Blob | null
  private readonly context: boolean
  constructor(
    alpha = 255,
    result: Blob | null = new Blob(['thumb']),
    context = true,
  ) {
    this.alpha = alpha
    this.result = result
    this.context = context
  }
  getContext() {
    if (!this.context) return null
    return {
      drawImage: (...args: unknown[]) => this.drawn.push(args),
      getImageData: (_x: number, _y: number, w: number, h: number) => {
        // Opaque grey, except that the last pixel has `alpha`.
        const data = new Uint8ClampedArray(w * h * 4).fill(200)
        for (let i = 3; i < data.length; i += 4) data[i] = 255
        data[data.length - 1] = this.alpha
        return { data }
      },
    }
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

const heic = () => new Blob(['ftypheic'], { type: 'image/heic' })

describe('needsClientThumbnail', () => {
  it('takes images the server cannot decode', () => {
    for (const type of [
      'image/heic',
      'image/heif',
      'image/avif',
      'image/tiff',
      'IMAGE/HEIC',
      'image/heic; charset=binary',
    ])
      expect(needsClientThumbnail(new Blob([], { type })), type).toBe(true)
  })

  it('leaves the server its own formats, and anything not an image', () => {
    for (const type of [
      'image/png',
      'image/apng',
      'image/jpeg',
      'image/jpg',
      'image/pjpeg',
      'image/gif',
      'image/webp',
      'application/pdf',
      '',
    ])
      expect(needsClientThumbnail(new Blob([], { type })), type).toBe(false)
  })
})

describe('probeImage', () => {
  it('reports the upright size and a JPEG inside 800 × 600', async () => {
    const decoded = bitmap()
    const canvas = new StubCanvas()

    const probe = await probeImage(heic(), {
      decode: () => Promise.resolve(decoded),
      createCanvas: () => canvas as unknown as HTMLCanvasElement,
    })

    expect(probe).toEqual({
      info: { width: 4032, height: 3024 },
      poster: expect.any(Blob),
    })
    expect([canvas.width, canvas.height]).toEqual([800, 600])
    expect(canvas.drawn).toEqual([[decoded, 0, 0, 800, 600]])
    expect(canvas.encoded).toEqual({
      type: 'image/jpeg',
      quality: POSTER_JPEG_QUALITY,
    })
    expect(decoded.close).toHaveBeenCalledTimes(1)
  })

  it('makes a PNG when any pixel is not opaque', async () => {
    const canvas = new StubCanvas(128)
    await probeImage(heic(), {
      decode: () => Promise.resolve(bitmap(64, 64)),
      createCanvas: () => canvas as unknown as HTMLCanvasElement,
    })
    expect(canvas.encoded?.type).toBe('image/png')
    // Never upscaled.
    expect([canvas.width, canvas.height]).toEqual([64, 64])
  })

  it('keeps the size when the thumbnail will not encode', async () => {
    const decoded = bitmap()
    for (const canvas of [
      new StubCanvas(255, null),
      new StubCanvas(255, new Blob(['thumb']), false),
    ]) {
      const probe = await probeImage(heic(), {
        decode: () => Promise.resolve(decoded),
        createCanvas: () => canvas as unknown as HTMLCanvasElement,
      })
      expect(probe).toEqual({
        info: { width: 4032, height: 3024 },
        poster: null,
      })
    }
    expect(decoded.close).toHaveBeenCalledTimes(2)
  })

  it('sends nothing for an image this browser cannot decode', async () => {
    const probe = await probeImage(heic(), {
      decode: () => Promise.reject(new DOMException('no', 'InvalidStateError')),
      createCanvas: () => new StubCanvas() as unknown as HTMLCanvasElement,
    })
    expect(probe).toBeNull()
  })

  it('sends nothing for a decoded image with no size', async () => {
    const decoded = bitmap(0, 0)
    const probe = await probeImage(heic(), {
      decode: () => Promise.resolve(decoded),
      createCanvas: () => new StubCanvas() as unknown as HTMLCanvasElement,
    })
    expect(probe).toBeNull()
    expect(decoded.close).toHaveBeenCalledTimes(1)
  })

  it('gives up after its budget, and closes a bitmap that arrives late', async () => {
    const decoded = bitmap()
    let finish!: (value: ImageBitmap) => void
    const probe = await probeImage(heic(), {
      decode: () =>
        new Promise((resolve) => {
          finish = resolve
        }),
      createCanvas: () => new StubCanvas() as unknown as HTMLCanvasElement,
      timeoutMs: 20,
    })
    expect(probe).toBeNull()

    finish(decoded)
    await Promise.resolve()
    expect(decoded.close).toHaveBeenCalledTimes(1)
  })

  it('does nothing where the platform has no createImageBitmap', async () => {
    const original = globalThis.createImageBitmap
    // @ts-expect-error -- jsdom may or may not define it; remove it either way.
    delete globalThis.createImageBitmap
    try {
      expect(await probeImage(heic())).toBeNull()
    } finally {
      if (original !== undefined) globalThis.createImageBitmap = original
    }
  })
})
