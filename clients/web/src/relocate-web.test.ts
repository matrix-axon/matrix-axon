import { spawnSync } from 'node:child_process'
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { afterAll, describe, expect, it } from 'vitest'
import { BASE_MARKER, checkRelocatableIndex } from './base-path'

/**
 * `scripts/relocate-web.sh` against the one fixture every implementation of
 * ADR 0144 § 1 is tested with, once per case, on a scratch `dist`.
 */

// (jsdom gives `import.meta.url` an http: scheme, so not via a URL.)
const SCRIPT = resolve(import.meta.dirname, '../scripts/relocate-web.sh')
const FIXTURE: {
  valid: { input: string; href: string }[]
  invalid: { input: string; reason: string }[]
} = JSON.parse(
  readFileSync(
    resolve(import.meta.dirname, '../../../tests/fixtures/base-path.json'),
    'utf8',
  ),
)

const INDEX = `<!doctype html><html><head><!-- relocated by a script -->${BASE_MARKER}<meta charset="UTF-8" /><link rel="manifest" href="./manifest.webmanifest" /><script type="module" src="./assets/index-1a2b.js"></script></head><body></body></html>`

const scratch = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'relocate-'))
afterAll(() => rmSync(scratch, { recursive: true, force: true }))

let distCount = 0
function makeDist(index: string = INDEX): string {
  const dist = join(scratch, `dist-${distCount++}`)
  mkdirSync(join(dist, 'assets'), { recursive: true })
  writeFileSync(join(dist, 'index.html'), index)
  writeFileSync(join(dist, 'assets', 'index-1a2b.js'), 'export {}\n')
  writeFileSync(join(dist, 'version.json'), '{}\n')
  writeFileSync(join(dist, 'manifest.webmanifest'), '{}\n')
  return dist
}

function relocate(dist: string, base: string) {
  const run = spawnSync('sh', [SCRIPT, dist, base], { encoding: 'utf8' })
  return { status: run.status, stderr: run.stderr }
}

const index = (dist: string) => readFileSync(join(dist, 'index.html'), 'utf8')

// The script runs on Linux (the web container, static hosts). On Windows `sh`
// is MSYS, which drops the lone quote in `/a'b` from a command line Node hands
// it, and starts processes too slowly for the default test timeout.
describe.skipIf(process.platform === 'win32')('relocate-web.sh', () => {
  it.each(FIXTURE.valid)('relocates to $input as $href', (row) => {
    const dist = makeDist()
    const run = relocate(dist, row.input)
    expect(run.stderr).toBe('')
    expect(run.status).toBe(0)
    expect(index(dist)).toBe(
      INDEX.replace(BASE_MARKER, `<base href="${row.href}">`),
    )
  })

  it.each(FIXTURE.invalid)('refuses $input: $reason', (row) => {
    const dist = makeDist()
    const run = relocate(dist, row.input)
    expect(run.status).toBe(2)
    expect(run.stderr).toContain(row.reason)
    expect(index(dist)).toBe(INDEX)
  })

  it('gives /axon and /axon/ the same tag, never <base href="/axon">', () => {
    for (const base of ['/axon', '/axon/']) {
      const dist = makeDist()
      expect(relocate(dist, base).status).toBe(0)
      expect(index(dist)).toContain('<base href="/axon/">')
      expect(index(dist)).not.toContain('<base href="/axon">')
    }
  })

  it('refuses a base that shadows a name the bundle serves', () => {
    for (const base of ['/assets', '/version.json/x', '/index.html']) {
      const dist = makeDist()
      const run = relocate(dist, base)
      expect(run.status, base).toBe(2)
      expect(run.stderr).toContain('a name the bundle serves at its root')
      expect(index(dist)).toBe(INDEX)
    }
  })

  it('refuses a bundle with no marker, or one already relocated', () => {
    const dist = makeDist(INDEX.replace(BASE_MARKER, ''))
    expect(relocate(dist, '/axon').status).toBe(1)
    expect(relocate(dist, '/').status).toBe(1)

    const twice = makeDist()
    expect(relocate(twice, '/axon').status).toBe(0)
    const again = relocate(twice, '/other')
    expect(again.status).toBe(1)
    expect(again.stderr).toContain('already relocated')
    expect(index(twice)).toContain('<base href="/axon/">')

    const doubled = makeDist(INDEX.replace(BASE_MARKER, BASE_MARKER.repeat(2)))
    expect(relocate(doubled, '/axon').status).toBe(1)
  })
})

describe('checkRelocatableIndex', () => {
  it('accepts a relative index with one marker', () => {
    expect(checkRelocatableIndex(INDEX)).toBeNull()
  })

  it('refuses a missing or doubled marker', () => {
    expect(checkRelocatableIndex(INDEX.replace(BASE_MARKER, ''))).toMatch(
      /exactly one/,
    )
    expect(
      checkRelocatableIndex(INDEX.replace(BASE_MARKER, BASE_MARKER.repeat(2))),
    ).toMatch(/found 2/)
  })

  it('refuses a root-absolute load, which ignores <base>', () => {
    const problem = checkRelocatableIndex(
      INDEX.replace('./assets/index-1a2b.js', '/assets/index-1a2b.js'),
    )
    expect(problem).toMatch(/src="\/assets\/index-1a2b\.js/)
    expect(
      checkRelocatableIndex(
        INDEX.replace('<!-- relocated', '<!-- see <a href="/x"> -->\n<!--'),
      ),
    ).toBeNull()
    expect(
      checkRelocatableIndex(
        INDEX.replace('./manifest', '//cdn.example/manifest'),
      ),
    ).toBeNull()
  })
})
