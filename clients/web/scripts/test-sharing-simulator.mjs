import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, join } from 'node:path'
import { fileURLToPath } from 'node:url'

import {
  collectDiagnostics,
  readTestTree,
  retryWarnings,
} from './sharing-diagnostics.mjs'
import {
  createStandardPhone,
  pickPhone,
  rankDevice,
} from './sharing-simulator-device.mjs'

// Run the real shared-module XCTest suite under iOS, without installing or
// changing Axon itself. Signing and physical Keychain acceptance stay separate.
const source = fileURLToPath(
  new URL('../src-tauri/incoming-share/', import.meta.url),
)
const output = mkdtempSync(join(tmpdir(), 'axon-sharing-simulator-'))
const startedAt = Date.now()
// Where to keep the result bundles and crash reports of a failed run. CI sets it
// and uploads what is there; locally it is unset and nothing is copied.
const diagnostics = process.env.AXON_SHARING_DIAGNOSTICS
const keepDiagnostics = () => {
  if (!diagnostics) return
  try {
    const kept = collectDiagnostics({
      output,
      destination: diagnostics,
      since: startedAt,
    })
    console.log(`Kept ${kept.length} diagnostic file(s) in ${diagnostics}.`)
  } catch (error) {
    // The failure being reported is the test's, not this.
    console.warn(
      `::warning::could not keep the simulator diagnostics: ${error.message}`,
    )
  }
}
// Unique identities also prevent an installed XCTest runner from reusing an
// older test bundle when its version has not changed between local runs.
const hostId = `org.matrixaxon.sharingtest.x${basename(output).replaceAll('-', '').toLowerCase()}`
const activation = JSON.parse(
  readFileSync(new URL('ios-share-activation.json', import.meta.url), 'utf8'),
)
const run = (command, args, timeout = 600_000) =>
  execFileSync(command, args, { stdio: 'inherit', timeout })
const sdk = execFileSync(
  'xcrun',
  ['--sdk', 'iphonesimulator', '--show-sdk-version'],
  {
    encoding: 'utf8',
    timeout: 15_000,
  },
).trim()
const devices = Object.entries(
  JSON.parse(
    execFileSync('xcrun', ['simctl', 'list', 'devices', 'available', '-j'], {
      encoding: 'utf8',
      timeout: 15_000,
    }),
  ).devices,
).flatMap(([runtime, devices]) =>
  devices.map((device) => ({ ...device, runtime })),
)
const requested = process.env.AXON_SHARING_SIMULATOR
const phones = devices.filter((device) => device.name.startsWith('iPhone'))
const matching = phones.filter(
  (device) =>
    device.runtime.split('.iOS-')[1]?.split('-').slice(0, 2).join('.') ===
    sdk.split('.').slice(0, 2).join('.'),
)
let device = requested
  ? devices.find((device) => device.udid === requested)
  : (pickPhone(matching) ?? pickPhone(phones))
console.log(
  `iPhone simulators on SDK ${sdk}: ${matching.map((device) => device.name).join(', ') || '(none)'}`,
)
if (device === undefined)
  throw new Error(
    'No available iPhone simulator. Install an iOS runtime in Xcode; optionally set AXON_SHARING_SIMULATOR to its UDID.',
  )
// The Xcode 27 runtime ships only "iPhone Duo", a screen these tests were not made for.
// When nothing standard is installed, make a standard one from the runtime's supported
// device types, and remove it afterwards; if that cannot be done the Duo is used.
let created
if (!requested && rankDevice(device.name) >= 3) {
  created = createStandardPhone({
    runtime: device.runtime,
    exec: (args) =>
      execFileSync('xcrun', ['simctl', ...args], {
        encoding: 'utf8',
        timeout: 60_000,
      }),
  })
  if (created) {
    console.log(
      `Created ${created.name} (${created.udid}) instead of ${device.name}.`,
    )
    device = created
    // Removed however the script ends, not only when the test run below finishes: a
    // throw while booting it or generating the project, before that try, would leave a
    // simulator behind on every such failure. An 'exit' listener runs on a normal end,
    // on process.exit and on an uncaught exception, and Ctrl-C and TERM are turned into
    // exits so that they run it too.
    const madeUdid = created.udid
    process.once('exit', () => {
      for (const action of ['shutdown', 'delete']) {
        try {
          execFileSync('xcrun', ['simctl', action, madeUdid], {
            stdio: 'ignore',
            timeout: 60_000,
          })
        } catch {
          /* Only the simulator this made is ever removed, and a failure to is not news. */
        }
      }
    })
    for (const [signal, code] of [
      ['SIGINT', 130],
      ['SIGTERM', 143],
    ])
      process.once(signal, () => process.exit(code))
  }
}
console.log(
  `Simulator SDK ${sdk}; selected ${device.name} (${device.runtime}).`,
)
if (device.state !== 'Booted')
  run('xcrun', ['simctl', 'boot', device.udid], 30_000)
// A fresh CI simulator migrates OS data on first boot; allow the same bounded
// ten-minute budget as each test build instead of timing out mid-migration.
run('xcrun', ['simctl', 'bootstatus', device.udid, '-b'])
const project = {
  name: 'SharingFoundationTests',
  options: { deploymentTarget: { iOS: '15.0' } },
  packages: { AxonIncomingShare: { path: source } },
  targets: {
    ShareExtension: {
      type: 'app-extension',
      platform: 'iOS',
      sources: [join(source, '../share-extension')],
      dependencies: [{ package: 'AxonIncomingShare' }],
      settings: {
        base: {
          PRODUCT_BUNDLE_IDENTIFIER: `${hostId}.Share`,
          GENERATE_INFOPLIST_FILE: 'YES',
          CODE_SIGNING_ALLOWED: 'NO',
          APPLICATION_EXTENSION_API_ONLY: 'YES',
          SWIFT_VERSION: '5.0',
          CURRENT_PROJECT_VERSION: '1',
          MARKETING_VERSION: '1.0',
        },
      },
      info: {
        path: 'ShareExtension.plist',
        properties: {
          CFBundleDisplayName: 'AxonShareTest',
          CFBundleVersion: '1',
          CFBundleShortVersionString: '1.0',
          NSExtension: {
            NSExtensionPointIdentifier: 'com.apple.share-services',
            NSExtensionPrincipalClass:
              '$(PRODUCT_MODULE_NAME).ShareViewController',
            NSExtensionAttributes: { NSExtensionActivationRule: activation },
          },
        },
      },
    },
    ShareSource: {
      type: 'application',
      platform: 'iOS',
      // iOS 27 stops an app that has no scene manifest at launch, so the host
      // declares one; Source.swift's SourceSceneDelegate makes its window.
      info: {
        path: 'ShareSource.plist',
        properties: {
          UIApplicationSceneManifest: {
            UIApplicationSupportsMultipleScenes: false,
            UISceneConfigurations: {
              UIWindowSceneSessionRoleApplication: [
                {
                  UISceneConfigurationName: 'Default',
                  UISceneDelegateClassName:
                    '$(PRODUCT_MODULE_NAME).SourceSceneDelegate',
                },
              ],
            },
          },
        },
      },
      sources: [
        join(source, '../share-extension-tests/Source.swift'),
        join(source, '../share-extension/ShareViewController.swift'),
      ],
      dependencies: [
        { target: 'ShareExtension', embed: true },
        { package: 'AxonIncomingShare' },
      ],
      settings: {
        base: {
          PRODUCT_BUNDLE_IDENTIFIER: hostId,
          INFOPLIST_KEY_CFBundleDisplayName: 'AxonShareTest',
          INFOPLIST_KEY_UILaunchScreen_Generation: 'YES',
          GENERATE_INFOPLIST_FILE: 'YES',
          CODE_SIGNING_ALLOWED: 'NO',
          SWIFT_VERSION: '5.0',
          CURRENT_PROJECT_VERSION: '1',
          MARKETING_VERSION: '1.0',
        },
      },
    },
    ActivationTests: {
      type: 'bundle.ui-testing',
      platform: 'iOS',
      sources: [
        join(source, '../share-extension-tests/ActivationUITests.swift'),
      ],
      dependencies: [{ target: 'ShareSource' }],
      settings: {
        base: {
          PRODUCT_BUNDLE_IDENTIFIER: `${hostId}.Tests`,
          TEST_TARGET_NAME: 'ShareSource',
          GENERATE_INFOPLIST_FILE: 'YES',
          CODE_SIGNING_ALLOWED: 'NO',
          SWIFT_VERSION: '5.0',
        },
      },
    },
    ComposerTests: {
      type: 'bundle.unit-test',
      platform: 'iOS',
      sources: [
        join(source, '../share-extension/ShareViewController.swift'),
        join(source, '../share-extension-tests/ComposerLifecycleTests.swift'),
      ],
      dependencies: [{ package: 'AxonIncomingShare' }],
      settings: {
        base: {
          PRODUCT_BUNDLE_IDENTIFIER: 'org.matrixaxon.composer.tests',
          GENERATE_INFOPLIST_FILE: 'YES',
          CODE_SIGNING_ALLOWED: 'NO',
          SWIFT_VERSION: '5.0',
        },
      },
    },
    FoundationTests: {
      type: 'bundle.unit-test',
      platform: 'iOS',
      sources: [join(source, 'Tests/AxonIncomingShareTests')],
      dependencies: [{ package: 'AxonIncomingShare' }],
      settings: {
        base: {
          PRODUCT_BUNDLE_IDENTIFIER: 'org.matrixaxon.foundation.tests',
          GENERATE_INFOPLIST_FILE: 'YES',
          CODE_SIGNING_ALLOWED: 'NO',
          SWIFT_VERSION: '5.0',
        },
      },
    },
  },
  schemes: {
    FoundationTests: {
      build: {
        targets: {
          FoundationTests: 'test',
          ComposerTests: 'test',
          ShareExtension: 'all',
        },
      },
      test: { targets: ['FoundationTests', 'ComposerTests'] },
    },
    ActivationTests: {
      build: { targets: { ShareSource: 'all', ActivationTests: 'all' } },
      test: { targets: ['ActivationTests'] },
    },
  },
}
writeFileSync(join(output, 'project.yml'), JSON.stringify(project))
// A loaded shared runner has exceeded 30 s here and died ETIMEDOUT. Project
// generation is idempotent, so retry that infrastructure timeout once; any other
// failure propagates. Of the test suites below, only a failed UI test is retried.
const generate = () =>
  run('xcodegen', ['generate', '--spec', join(output, 'project.yml')], 120_000)
try {
  generate()
} catch (error) {
  if (error?.code !== 'ETIMEDOUT') throw error
  console.warn('::warning::xcodegen timed out; retrying once')
  // SIGTERM can leave a half-written project; start the retry from nothing.
  rmSync(join(output, 'SharingFoundationTests.xcodeproj'), {
    recursive: true,
    force: true,
  })
  generate()
}
console.log(
  `Testing on ${device.name}. Results: ${join(output, 'results.xcresult')}`,
)
const xcodebuild = (action, scheme, extra, timeout) =>
  run(
    'xcodebuild',
    [
      action,
      '-project',
      join(output, 'SharingFoundationTests.xcodeproj'),
      '-scheme',
      scheme,
      '-destination',
      `platform=iOS Simulator,id=${device.udid}`,
      '-derivedDataPath',
      join(output, 'DerivedData'),
      ...extra,
      'CODE_SIGNING_ALLOWED=NO',
    ],
    timeout,
  )
try {
  // Each scheme is built before its tests run, so a slow build and slow tests each
  // meet their own cap, and the log says which one ran out. Both schemes share one
  // DerivedData, so the second build compiles only its own targets. On Xcode 27.2
  // the first build took about two minutes; under the 27.3 Release Candidate it was
  // still going after fourteen, which used to read as a test-phase timeout.
  // Each step writes a result bundle of its own, which a failed run keeps.
  xcodebuild(
    'build-for-testing',
    'FoundationTests',
    ['-resultBundlePath', join(output, 'build-foundation.xcresult')],
    900_000,
  )
  // The unit tests themselves take under a minute when green.
  xcodebuild(
    'test-without-building',
    'FoundationTests',
    ['-resultBundlePath', join(output, 'results.xcresult')],
    600_000,
  )
  xcodebuild(
    'build-for-testing',
    'ActivationTests',
    ['-resultBundlePath', join(output, 'build-activation.xcresult')],
    600_000,
  )
  // Eight UI scenarios, their simulator launches, and result-bundle finalization
  // take about 13 and a half minutes when green; a slow Xcode 27.2 runner took more
  // than fifteen, with the eighth and longest, about four minutes, still running.
  // They drive the real share sheet, which sometimes never appears on a loaded
  // runner, so a failed test runs once more; only the tests that failed run again.
  // A pass on that retry still passes, and is reported as a warning below.
  xcodebuild(
    'test-without-building',
    'ActivationTests',
    [
      '-resultBundlePath',
      join(output, 'activation.xcresult'),
      '-retry-tests-on-failure',
      '-test-iterations',
      '2',
    ],
    1_800_000,
  )
  for (const line of retryWarnings(
    readTestTree(join(output, 'activation.xcresult')),
  ))
    console.log(line)
} catch (error) {
  keepDiagnostics()
  throw error
} finally {
  for (const identifier of [hostId, `${hostId}.Tests.xctrunner`]) {
    try {
      run('xcrun', ['simctl', 'uninstall', device.udid, identifier], 30_000)
    } catch {
      /* Only these disposable test identities are eligible for cleanup. */
    }
  }
}
