import { execFileSync } from 'node:child_process'
import {
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  statSync,
  writeFileSync,
} from 'node:fs'
import { homedir } from 'node:os'
import { basename, join } from 'node:path'

// What to keep from a failed simulator run, so that a failure on a runner can be
// read afterwards. The script that runs the tests puts its result bundles in a
// temporary directory and leaves them there, which a CI runner throws away.
// A host app that "crashed" says nothing more than that without them: the reason
// is in the crash report the host wrote, and in the result bundle.

// The result bundles a run can leave, in the order it makes them: each scheme's build,
// then its tests. A build that fails or runs out of time leaves only its own bundle.
export const resultBundles = [
  'build-foundation.xcresult',
  'results.xcresult',
  'build-activation.xcresult',
  'activation.xcresult',
]

/**
 * The failures of one result bundle as JSON, or '' when Xcode cannot say. A
 * build's bundle holds build results, and a test run's test results.
 */
export const summarizeBundle = (bundle) => {
  const args = basename(bundle).startsWith('build-')
    ? ['build-results']
    : ['test-results', 'summary']
  try {
    return execFileSync(
      'xcrun',
      ['xcresulttool', 'get', ...args, '--path', bundle],
      { encoding: 'utf8', timeout: 60_000, maxBuffer: 32 * 1024 * 1024 },
    )
  } catch {
    return ''
  }
}

/**
 * Copies the result bundles under `output`, a summary of each, and the crash
 * reports written since `since` (epoch milliseconds) into `destination`.
 * Returns what it kept. Anything that cannot be copied is skipped: this runs
 * after a failure and must never replace that failure with its own.
 */
export const collectDiagnostics = ({
  output,
  destination,
  since,
  reportsDir = join(homedir(), 'Library', 'Logs', 'DiagnosticReports'),
  summarize = summarizeBundle,
}) => {
  const kept = []
  mkdirSync(destination, { recursive: true })
  for (const name of resultBundles) {
    const from = join(output, name)
    if (!existsSync(from)) continue
    try {
      cpSync(from, join(destination, name), { recursive: true })
      kept.push(name)
    } catch {
      continue
    }
    const summary = summarize(from)
    if (summary) {
      writeFileSync(join(destination, `${name}.summary.json`), summary)
      kept.push(`${name}.summary.json`)
    }
  }
  let reports = []
  try {
    reports = readdirSync(reportsDir).filter(
      (file) =>
        /\.(ips|crash)$/.test(file) &&
        statSync(join(reportsDir, file)).mtimeMs >= since,
    )
  } catch {
    // No reports folder: nothing crashed on this machine.
  }
  if (reports.length > 0) mkdirSync(join(destination, 'crash-reports'))
  for (const file of reports) {
    try {
      cpSync(join(reportsDir, file), join(destination, 'crash-reports', file))
      kept.push(`crash-reports/${file}`)
    } catch {
      continue
    }
  }
  return kept
}

// A UI test that fails and then passes on its retry is a passing run, so without
// this nobody would hear about it. The tree is `xcresulttool get test-results
// tests` JSON: such a test is a passing "Test Case" with a failing "Repetition"
// child (Xcode 26.6, read from a real bundle).

/** The tests that passed only on a retry, with the first attempt's messages. */
export const retriedTests = (tree) => {
  const found = []
  const visit = (node) => {
    if (node === null || typeof node !== 'object') return
    const children = Array.isArray(node.children) ? node.children : []
    if (node.nodeType === 'Test Case' && node.result === 'Passed') {
      const failed = children.filter(
        (child) =>
          child?.nodeType === 'Repetition' && child.result === 'Failed',
      )
      if (failed.length > 0)
        found.push({
          name: node.nodeIdentifier ?? node.name ?? 'unnamed test',
          messages: failed.flatMap((repetition) =>
            (repetition.children ?? [])
              .filter((child) => child?.nodeType === 'Failure Message')
              .map((child) => child.name),
          ),
        })
      return
    }
    children.forEach(visit)
  }
  ;(tree?.testNodes ?? []).forEach(visit)
  return found
}

/**
 * Reads a result bundle's test tree, or returns undefined when Xcode cannot.
 * Like summarizeBundle, it never throws: it reports on a run that passed.
 */
export const readTestTree = (bundle) => {
  try {
    return JSON.parse(
      execFileSync(
        'xcrun',
        ['xcresulttool', 'get', 'test-results', 'tests', '--path', bundle],
        { encoding: 'utf8', timeout: 60_000, maxBuffer: 32 * 1024 * 1024 },
      ),
    )
  } catch {
    return undefined
  }
}

/** GitHub warning lines for the retried tests in `tree`, one per test. */
export const retryWarnings = (tree) =>
  retriedTests(tree).map(({ name, messages }) => {
    const why = messages.length > 0 ? `: ${messages.join('; ')}` : ''
    // A workflow command ends at a newline, and % starts an escape.
    const text = `${name} failed, then passed on its retry${why}`
      .replaceAll('%', '%25')
      .replaceAll('\r', '%0D')
      .replaceAll('\n', '%0A')
    return `::warning title=iOS sharing test passed only on retry::${text}`
  })
