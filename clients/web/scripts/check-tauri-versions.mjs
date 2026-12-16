// Fails when a Tauri crate and its JS package resolve to different major.minor
// versions: `tauri` against `@tauri-apps/api`, and each `tauri-plugin-<name>`
// against `@tauri-apps/plugin-<name>`.
//
// The Tauri CLI refuses to build such a tree ("Found version mismatched Tauri
// packages"), but nothing in the pre-push gate runs the CLI, and cargo can move
// a plugin crate on its own: resolving gtk 0.19 for Tauri 2.13 took
// `tauri-plugin-fs` 2.5 -> 2.8 and `tauri-plugin-dialog` 2.7 -> 2.9 while their
// JS packages stayed put, and only CI's Android build noticed (#1506).
//
// The rule copies `installed_tauri_packages` and `mismatched` in
// crates/tauri-cli/src/info/plugins.rs (tauri-cli v2.13.1). If the CLI's rule
// changes, this check does not follow it; the Android and desktop builds,
// which run the real CLI, remain the backstop.
//
// It reads the two lockfiles and nothing else: no cargo, and no node_modules.
// A push that changes only `src-tauri/Cargo.lock` never installs the web
// dependencies in the gate's worktree, and that is exactly the push this check
// is for. pnpm-lock.yaml is read with a line parser rather than a YAML library
// for the same reason, and the parser fails loudly when it stops finding what
// package.json says is there.
//
// Before checking, it runs its own unit tests (test-check-tauri-versions.mjs),
// so the pre-push hook and CI's pre-commit step run them too.
//
// Usage: node clients/web/scripts/check-tauri-versions.mjs

import { spawnSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

import { isEntryPoint } from './is-entry-point.mjs'

// The lockfile major this parser understands. pnpm 9 through 12 write '9.0'.
const LOCKFILE_MAJOR = '9'

// `name` -> every version of that crate in Cargo.lock. A crate can appear at
// more than one version; each one is checked.
export const cargoLockVersions = (text) => {
  const versions = new Map()
  for (const block of text.split(/^\[\[package\]\]$/m).slice(1)) {
    const name = /^name = "([^"]+)"$/m.exec(block)?.[1]
    const version = /^version = "([^"]+)"$/m.exec(block)?.[1]
    if (!name || !version) continue
    versions.set(name, [...(versions.get(name) ?? []), version])
  }
  return versions
}

// `name` -> resolved version, for the direct dependencies of the root importer
// (`.`) in pnpm-lock.yaml. pnpm 12 writes the package manager's own lock as a
// first YAML document, which has a `.` importer of its own, so every document
// is read and only dependency sections are taken from them.
export const pnpmImporterVersions = (text) => {
  const versions = new Map()
  let lockfileVersion = null
  for (const doc of text.split(/^---$/m)) {
    const declared = /^lockfileVersion: '([^']+)'$/m.exec(doc)?.[1]
    if (declared) lockfileVersion = declared
    const lines = doc.split('\n')
    let inImporters = false
    let inRoot = false
    let inDeps = false
    let pending = null
    for (const line of lines) {
      if (/^\S/.test(line)) {
        inImporters = line === 'importers:'
        inRoot = inDeps = false
        continue
      }
      if (!inImporters) continue
      if (/^ {2}\S/.test(line)) {
        inRoot = line === '  .:'
        inDeps = false
        continue
      }
      if (!inRoot) continue
      if (/^ {4}\S/.test(line)) {
        inDeps =
          /^ {4}(dependencies|devDependencies|optionalDependencies):$/.test(
            line,
          )
        pending = null
        continue
      }
      if (!inDeps) continue
      const name = /^ {6}'?([^':\s]+)'?:$/.exec(line)?.[1]
      if (name) {
        pending = name
        continue
      }
      const version = /^ {8}version: ([^\s(]+)/.exec(line)?.[1]
      if (version && pending) {
        versions.set(pending, version)
        pending = null
      }
    }
  }
  if (lockfileVersion === null) {
    throw new Error('pnpm-lock.yaml declares no lockfileVersion')
  }
  if (lockfileVersion.split('.')[0] !== LOCKFILE_MAJOR) {
    throw new Error(
      `pnpm-lock.yaml is lockfileVersion ${lockfileVersion}; ` +
        `check-tauri-versions.mjs reads ${LOCKFILE_MAJOR}.x. Update its parser.`,
    )
  }
  // The project always has direct dependencies, so finding none means the
  // layout moved (a renamed `importers:` or `.` key, a new section name, a
  // different indent). Fail here rather than leave it to `checkVersions`
  // noticing a declared @tauri-apps package is missing, which only works
  // while package.json declares one.
  if (versions.size === 0) {
    throw new Error(
      "pnpm-lock.yaml: found no dependencies under importers -> '.'; " +
        'its layout has changed. Update check-tauri-versions.mjs.',
    )
  }
  return versions
}

// The JS package the CLI pairs with `crate`, or null for a crate it ignores.
export const jsPackageFor = (crate) => {
  if (crate === 'tauri') return '@tauri-apps/api'
  if (crate.startsWith('tauri-plugin-')) {
    return `@tauri-apps/plugin-${crate.slice('tauri-plugin-'.length)}`
  }
  return null
}

const majorMinor = (version) => version.split('.').slice(0, 2).join('.')

// The `@tauri-apps/*` packages package.json depends on directly.
export const declaredTauriPackages = (packageJson) =>
  Object.keys({
    ...packageJson.dependencies,
    ...packageJson.devDependencies,
    ...packageJson.optionalDependencies,
  })
    .filter((name) => name.startsWith('@tauri-apps/'))
    .sort()

// { pairs, mismatched, problems }. A problem is a parse failure the caller must
// treat as a failure: without it, a parser that finds nothing would pass.
export const checkVersions = ({ cargoLock, pnpmLock, packageJson }) => {
  const crates = cargoLockVersions(cargoLock)
  const js = pnpmImporterVersions(pnpmLock)
  const problems = declaredTauriPackages(packageJson)
    .filter((name) => !js.has(name))
    .map(
      (name) =>
        `${name} is in package.json but was not found in pnpm-lock.yaml's ` +
        `root importer; the lockfile is stale or its format has changed`,
    )
  if (!crates.has('tauri')) {
    problems.push(
      'Cargo.lock has no `tauri` package; is this the shell lockfile?',
    )
  }
  const pairs = []
  for (const [crate, versions] of [...crates].sort(([a], [b]) =>
    a.localeCompare(b),
  )) {
    const name = jsPackageFor(crate)
    if (!name || !js.has(name)) continue
    for (const version of versions) {
      pairs.push({
        crate,
        crateVersion: version,
        js: name,
        jsVersion: js.get(name),
      })
    }
  }
  const mismatched = pairs.filter(
    ({ crateVersion, jsVersion }) =>
      majorMinor(crateVersion) !== majorMinor(jsVersion),
  )
  return { pairs, mismatched, problems }
}

const main = () => {
  const here = (path) => fileURLToPath(new URL(path, import.meta.url))
  const tests = spawnSync(
    process.execPath,
    ['--test', here('./test-check-tauri-versions.mjs')],
    {
      stdio: 'inherit',
    },
  )
  if (tests.status !== 0) return 1

  const { pairs, mismatched, problems } = checkVersions({
    cargoLock: readFileSync(here('../src-tauri/Cargo.lock'), 'utf8'),
    pnpmLock: readFileSync(here('../pnpm-lock.yaml'), 'utf8'),
    packageJson: JSON.parse(readFileSync(here('../package.json'), 'utf8')),
  })
  for (const problem of problems)
    console.error(`check-tauri-versions: ${problem}`)
  if (mismatched.length > 0) {
    console.error(
      'check-tauri-versions: these Tauri crates and JS packages disagree on ' +
        'major.minor, so the Tauri CLI will refuse to build:',
    )
    for (const { crate, crateVersion, js, jsVersion } of mismatched) {
      console.error(
        `  ${crate} ${crateVersion} (Cargo.lock)  <->  ${js} ${jsVersion} (pnpm-lock.yaml)`,
      )
    }
    console.error(
      "Move the JS package in clients/web/package.json to the crate's " +
        'major.minor (or pin the crate back), then `pnpm install`.',
    )
  }
  if (problems.length > 0 || mismatched.length > 0) return 1
  console.log(
    `check-tauri-versions: ${pairs.length} crate/JS pairs agree on major.minor`,
  )
  return 0
}

if (isEntryPoint(import.meta.url)) process.exitCode = main()
